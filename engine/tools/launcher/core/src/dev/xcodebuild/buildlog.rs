//! Xcode's build log from a Swift Build build, for the stand-in's console and result bundles.
//!
//! Xcode makes its build log from the build service's messages: one section per task, titled with the task's
//! execution description ("Link XCTestDemoTests (arm64)", "Compiling App.swift"), its command ("<rule info> (in
//! target 'T' from project 'P')", then the command line Swift Build gives for display), what the task printed, the
//! diagnostics it emitted (as messages, and the notes also in its output), its metrics (a TaskMetrics attachment), the
//! file it works on, its result; a task's own tasks are its subsections. xcodebuild prints the same log as its build
//! console. sweetpad runs Swift Build's swbuild, which prints those messages as JSON; `x86sim tool swbuild-events`
//! keeps them, each with the time it arrived ("_t"). The log is `xcresulttool get log --type build`'s shape.
use regex_lite::Regex;
use serde_json::{json, Map, Value as J};
use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

/// 2001-01-01 (Swift Build's task metrics count microseconds from it)
const REFERENCE_DATE: f64 = 978307200.0;

/// Xcode's own steps before it hands the build to the build service: no build service message names them; their
/// times are spread before the first task
const XCODE_STEPS: [(&str, Option<&str>); 5] = [
    ("Compute target dependency graph for package preparation", Some("ComputePackagePrebuildTargetDependencyGraph")),
    ("Prepare packages", None),
    ("Create build request", Some("CreateBuildRequest")),
    ("Send project description to build service", Some("SendProjectDescription")),
    ("Create build operation", Some("CreateBuildOperation")),
];
const DIAG_KINDS: [&str; 4] = ["note", "warning", "error", "remark"];

/// {(file, line, column): Xcode's issue type} of a task's serialized diagnostics
type Categories = HashMap<(String, i64, i64), String>;

fn kind(e: &J) -> &str {
    e["kind"].as_str().unwrap_or("")
}

fn st<'a>(e: &'a J, k: &str) -> &'a str {
    e[k].as_str().unwrap_or("")
}

/// a JSON id as a map key (Swift Build's ids are numbers)
fn key(v: &J) -> Option<String> {
    (!v.is_null()).then(|| v.to_string())
}

/// Python's round(x, 6)
fn round6(x: f64) -> f64 {
    format!("{x:.6}").parse().unwrap_or(x)
}

fn cap(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// The events swbuild-events wrote ([] when there are none)
pub fn read_events(path: Option<&Path>) -> Vec<J> {
    let Some(text) = path.and_then(|p| std::fs::read(p).ok()) else { return vec![] };
    String::from_utf8_lossy(&text).lines().filter_map(|l| serde_json::from_str::<J>(l).ok()).filter(J::is_object).collect()
}

/// A product packaging task's "Entitlements:" dictionary as Apple's Foundation prints it (old-style plist: a key or
/// string with anything but letters, digits, _ and $ quoted); swift-corelibs-foundation prints those bare
fn apple_entitlements_text(text: &str) -> String {
    if !text.contains("Entitlements:") {
        return text.to_string();
    }
    static KV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)([^\s=]+) = (.*?)(;?)$").unwrap());
    static TOK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)([^\s(){},;]+)(,?)$").unwrap());
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_$]+$").unwrap());
    let q = |t: &str| if t.starts_with('"') || PLAIN.is_match(t) { t.to_string() } else { format!("\"{}\"", t.replace('\\', "\\\\").replace('"', "\\\"")) };
    let mut inside = false;
    let lines: Vec<String> = text
        .split('\n')
        .map(|ln| {
            let s = ln.trim();
            if s == "Entitlements:" {
                inside = true;
            } else if inside && (s.starts_with("builtin-") || s.starts_with('/')) {
                inside = false;
            }
            if !inside {
                return ln.to_string();
            }
            if let Some(m) = KV.captures(ln) {
                let v = if m[3].trim().starts_with(['(', '{']) { m[3].to_string() } else { q(&m[3]) };
                format!("{}{} = {v}{}", &m[1], q(&m[2]), &m[4])
            } else if let Some(m) = TOK.captures(ln).filter(|_| s != "Entitlements:") {
                format!("{}{}{}", &m[1], q(&m[2]), &m[3])
            } else {
                ln.to_string()
            }
        })
        .collect();
    lines.join("\n")
}

fn section(title: &str, start: f64, end: f64, details: Option<String>, domain: &str) -> Map<String, J> {
    let mut s = json!({"title": title, "startTime": round6(start), "duration": (end - start).max(0.0), "result": "succeeded", "domainType": domain, "messages": [],
                       "subsections": [], "attachments": []});
    if let Some(d) = details {
        s["commandInvocationDetails"] = json!({"commandDetails": d, "emittedOutput": "", "exitCode": 0});
    }
    match s {
        J::Object(m) => m,
        _ => Map::new(),
    }
}

/// A note as Swift Build's output stream carries it (Xcode appends it to the task's output): "note: message (in
/// target ...)", its child notes below it, four spaces deeper each level, without the "note: "
fn note_text(d: &J, suffix: &str, depth: usize) -> String {
    let head = if depth == 0 { format!("{}: ", d["kind"].as_str().unwrap_or("note")) } else { String::new() };
    let mut out = format!("{}{head}{}{}\n", "    ".repeat(depth), st(d, "message"), if depth == 0 { suffix } else { "" });
    for c in d["childDiagnostics"].as_array().into_iter().flatten() {
        out += &note_text(c, suffix, depth + 1);
    }
    out
}

fn path_location(d: &J) -> Option<J> {
    let loc = &d["location"];
    (loc["locationType"] == "path" && loc["path"].as_str().is_some_and(|p| !p.is_empty())).then(|| json!({"path": loc["path"], "line": loc["line"], "column": loc["column"]}))
}

/// A diagnostic as a build log message (title capitalized, its children as annotations; an error or warning's
/// category is its issue type)
fn message(d: &J, category: Option<String>) -> J {
    let typ = match kind(d) {
        "error" => "error",
        "warning" => "warning",
        _ => "notice",
    };
    let t = cap(st(d, "message"));
    let category = category.unwrap_or_else(|| match typ {
        "error" => "Error".into(),
        "warning" => "Warning".into(),
        _ => "Notice".into(),
    });
    let ann: Vec<J> = d["childDiagnostics"].as_array().into_iter().flatten().map(|c| json!({"title": st(c, "message")})).collect();
    let mut m = json!({"type": typ, "title": t, "shortTitle": t, "category": category, "annotations": ann});
    if let Some(mut loc) = path_location(d) {
        loc["time"] = d["_t"].clone();
        m["location"] = loc;
    }
    m
}

struct Sec {
    v: Map<String, J>,
    children: Vec<usize>,
    started: J,
}

/// The build's activity log
pub fn build_log(events: &[J], title: &str, started: Option<f64>, ended: Option<f64>, ok: bool) -> J {
    let targets: HashMap<String, &J> = events.iter().filter(|e| kind(e) == "targetStarted").filter_map(|e| Some((key(&e["id"])?, e))).collect();
    let suffix = |e: &J| key(&e["targetID"]).and_then(|t| targets.get(&t)).map(|t| format!(" (in target '{}' from project '{}')", st(t, "name"), st(t, "projectName"))).unwrap_or_default();
    let times: Vec<f64> = events.iter().filter_map(|e| e["_t"].as_f64()).collect();
    let min = times.iter().copied().reduce(f64::min);
    let first = min.unwrap_or(started.unwrap_or(0.0));
    let started = started.filter(|s| *s != 0.0).unwrap_or(first);
    let ended = ended.filter(|s| *s != 0.0).unwrap_or_else(|| times.iter().copied().reduce(f64::max).unwrap_or(started));
    let (mut arena, mut top): (Vec<Sec>, Vec<usize>) = (vec![], vec![]);
    let mut secs: HashMap<String, usize> = HashMap::new();
    let mut out_of: HashMap<String, Vec<String>> = HashMap::new();
    let mut cats: HashMap<String, Categories> = HashMap::new();
    for e in events {
        match kind(e) {
            "taskStarted" => {
                let mut details = format!("{}{}", st(e, "ruleInfo"), suffix(e));
                if let Some(c) = e["commandLineDisplayString"].as_str().filter(|c| !c.is_empty()) {
                    details += &format!("\n{}", apple_entitlements_text(c));
                }
                let at = e["_t"].as_f64().unwrap_or(started);
                let mut s = section(st(e, "executionDescription"), at, at, Some(details), "com.apple.dt.IDE.BuildLogSection");
                if let Some(p) = e["interestingPath"].as_str().filter(|p| !p.is_empty()) {
                    s.insert("location".into(), p.into());
                }
                let i = arena.len();
                arena.push(Sec { v: s, children: vec![], started: e.clone() });
                let id = key(&e["id"]).unwrap_or_default();
                secs.insert(id.clone(), i);
                out_of.insert(id, vec![]);
                match key(&e["parentID"]).and_then(|p| secs.get(&p)) {
                    Some(&p) => arena[p].children.push(i),
                    None => top.push(i),
                }
            }
            "taskOutput" => {
                if let Some(o) = key(&e["taskID"]).and_then(|t| out_of.get_mut(&t)) {
                    o.push(st(e, "data").to_string());
                }
            }
            k if DIAG_KINDS.contains(&k) => {
                let Some(tid) = key(&e["locationContext"]["taskID"]) else { continue };
                let Some(&i) = secs.get(&tid) else { continue }; // (on no task: the build's own, below)
                if e["appendToOutputStream"].as_bool().unwrap_or(false) || e["appendToOutputStream"].as_i64().is_some_and(|x| x != 0) {
                    let sfx = suffix(&arena[i].started);
                    out_of.entry(tid.clone()).or_default().push(note_text(e, &sfx, 0));
                }
                let m = if k == "error" || k == "warning" {
                    let c = cats.entry(tid).or_insert_with(|| dia_categories(&arena[i].started["serializedDiagnosticsPaths"]));
                    message(e, Some(issue_type(e, c)))
                } else {
                    message(e, None)
                };
                arena[i].v["messages"].as_array_mut().unwrap().push(m);
            }
            "taskComplete" => {
                let Some(&i) = key(&e["id"]).and_then(|id| secs.get(&id)) else { continue };
                let s = &mut arena[i].v;
                let res = e["result"].as_str();
                let r = match res {
                    Some("success") => "succeeded",
                    Some("failed") => "failed",
                    Some("cancelled") => "cancelled",
                    Some(x) if !x.is_empty() => x,
                    _ => "succeeded",
                };
                s.insert("result".into(), r.into());
                s["commandInvocationDetails"]["exitCode"] = (if res == Some("success") { 0 } else { 1 }).into();
                let m = &e["metrics"];
                if let Some(wc) = m.get("wcStartTime").filter(|_| m.as_object().is_some_and(|o| !o.is_empty())) {
                    let wcf = wc.as_f64().unwrap_or(0.0);
                    s.insert("startTime".into(), round6(wcf / 1e6 + REFERENCE_DATE).into());
                    let wd = m.get("wcDuration").cloned().unwrap_or(json!(0));
                    s.insert("duration".into(), (wd.as_f64().unwrap_or(0.0) / 1e6).into());
                    let g = |k: &str, d: &J| m.get(k).cloned().unwrap_or(d.clone());
                    // (Swift Build's numbers as they came, in Xcode's key order)
                    let data = format!("{{\"utime\":{},\"stime\":{},\"maxRSS\":{},\"wcStartTime\":{},\"wcDuration\":{}}}", g("utime", &wd), g("stime", &wd), g("maxRSS", &json!(0)), wc, wd);
                    s["attachments"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"uniformTypeIdentifier": "com.apple.dt.ActivityLogSectionAttachment.TaskMetrics", "typeMajorVersion": 1, "typeMinorVersion": 0, "data": data}));
                } else {
                    let st0 = s["startTime"].as_f64().unwrap_or(0.0);
                    s.insert("duration".into(), (e["_t"].as_f64().unwrap_or(st0) - st0).max(0.0).into());
                }
            }
            _ => {}
        }
    }
    for (tid, &i) in &secs {
        arena[i].v["commandInvocationDetails"]["emittedOutput"] = out_of.get(tid).map(|o| o.concat()).unwrap_or_default().into();
    }
    fn tree(arena: &[Sec], i: usize) -> J {
        let mut v = arena[i].v.clone();
        v.insert("subsections".into(), J::Array(arena[i].children.iter().map(|&c| tree(arena, c)).collect()));
        J::Object(v)
    }
    // the build's own diagnostics (no task): the log's messages
    let log_messages: Vec<J> =
        events.iter().filter(|e| DIAG_KINDS.contains(&kind(e)) && matches!(e["locationContext"]["locationType"].as_str(), None | Some("global" | "target"))).map(|e| message(e, None)).collect();
    let t0 = started.min(first);
    let step = if first > t0 { (first - t0) / XCODE_STEPS.len() as f64 } else { 0.0 };
    let mut subs: Vec<J> = XCODE_STEPS
        .iter()
        .enumerate()
        .map(|(i, (t, d))| {
            let at = t0 + i as f64 * step;
            J::Object(section(t, at, at + step, d.map(String::from), if d.is_none() { "com.apple.dt.IDE.LogSection" } else { "com.apple.dt.IDE.BuildLogSection" }))
        })
        .collect();
    subs.extend(top.iter().map(|&i| tree(&arena, i)));
    json!({"title": title, "startTime": t0, "duration": (ended - t0).max(0.0), "result": if ok { "succeeded" } else { "failed" },
           "domainType": "Xcode.IDEActivityLogDomainType.BuildLog", "messages": log_messages, "subsections": subs, "attachments": []})
}

/// The commands of the tasks that failed, as Xcode lists them after "The following build commands failed:" (rule
/// info and target, in the order they failed)
pub fn failed_commands(events: &[J]) -> Vec<String> {
    let targets: HashMap<String, &J> = events.iter().filter(|e| kind(e) == "targetStarted").filter_map(|e| Some((key(&e["id"])?, e))).collect();
    let started: HashMap<String, &J> = events.iter().filter(|e| kind(e) == "taskStarted").filter_map(|e| Some((key(&e["id"])?, e))).collect();
    events
        .iter()
        .filter(|e| kind(e) == "taskComplete" && e["result"] == "failed")
        .filter_map(|e| started.get(&key(&e["id"])?))
        .map(|s| {
            let t = key(&s["targetID"]).and_then(|t| targets.get(&t));
            format!("{}{}", st(s, "ruleInfo"), t.map(|t| format!(" (in target '{}' from project '{}')", st(t, "name"), st(t, "projectName"))).unwrap_or_default())
        })
        .collect()
}

static GROUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\[#([A-Za-z0-9_]+)\]\s*$").unwrap());

fn loc_key(d: &J) -> (String, i64, i64) {
    let l = path_location(d).unwrap_or_default();
    (l["path"].as_str().unwrap_or("").to_string(), l["line"].as_i64().unwrap_or(-1), l["column"].as_i64().unwrap_or(-1))
}

/// Xcode's issue type of an error or warning: the compiler's category (clang's "Semantic Issue", a Swift diagnostic
/// group), else "Swift Compiler Error" / "Clang ..." by the file, else "Uncategorized"
fn issue_type(d: &J, categories: &Categories) -> String {
    let k = if kind(d) == "error" { "Error" } else { "Warning" };
    if let Some(c) = d["component"]["categoryName"].as_str().filter(|c| !c.is_empty()) {
        return c.into();
    }
    if let Some(m) = GROUP.captures(st(d, "message")) {
        return m[1].into();
    }
    let lk = loc_key(d);
    if let Some(c) = categories.get(&lk).filter(|c| !c.is_empty()) {
        return c.clone();
    }
    static C: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.(c|cc|cpp|cxx|m|mm|h|hpp)$").unwrap());
    if lk.0.ends_with(".swift") {
        format!("Swift Compiler {k}")
    } else if C.is_match(&lk.0) {
        format!("Clang Compiler {k}")
    } else {
        "Uncategorized".into()
    }
}

/// The build's errors and warnings as Xcode's IssueSummary: severity, type, message (capitalized, its diagnostic
/// group left out), file, line, column (1-based), time
pub fn issues(events: &[J]) -> Vec<J> {
    let started: HashMap<String, &J> = events.iter().filter(|e| kind(e) == "taskStarted").filter_map(|e| Some((key(&e["id"])?, e))).collect();
    let mut cats: HashMap<Option<String>, Categories> = HashMap::new();
    let mut out = vec![];
    for d in events.iter().filter(|d| matches!(kind(d), "error" | "warning")) {
        let tid = key(&d["locationContext"]["taskID"]);
        let c = cats.entry(tid.clone()).or_insert_with(|| tid.as_ref().and_then(|t| started.get(t)).map(|s| dia_categories(&s["serializedDiagnosticsPaths"])).unwrap_or_default());
        let loc = path_location(d).unwrap_or(json!({}));
        let msg = GROUP.replace(st(d, "message"), "");
        out.push(json!({"severity": kind(d), "type": issue_type(d, c), "message": cap(&msg), "file": loc["path"], "line": loc["line"], "column": loc["column"], "time": d["_t"]}));
    }
    out
}

// ------------------------------------------------------------------------------------------------ .dia files

/// LLVM's bitstream (llvm/Bitstream): what a .dia file is written in
struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

#[derive(Clone)]
enum Op {
    Lit(u64),
    Fixed(u64),
    Vbr(u64),
    Array,
    Char6,
    Blob,
}

impl Bits<'_> {
    fn read(&mut self, n: u64) -> Option<u64> {
        let mut v = 0u64;
        for i in 0..n {
            let byte = *self.d.get(self.pos >> 3)?;
            v |= (((byte >> (self.pos & 7)) & 1) as u64) << i;
            self.pos += 1;
        }
        Some(v)
    }

    fn vbr(&mut self, n: u64) -> Option<u64> {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let piece = self.read(n)?;
            v |= (piece & ((1 << (n - 1)) - 1)).checked_shl(shift).unwrap_or(0);
            if piece & (1 << (n - 1)) == 0 {
                return Some(v);
            }
            shift += n as u32 - 1;
        }
    }

    fn align32(&mut self) {
        self.pos = (self.pos + 31) & !31;
    }

    fn done(&self) -> bool {
        self.pos >= self.d.len() * 8
    }

    fn abbrev(&mut self) -> Option<Vec<Op>> {
        let n = self.vbr(5)? as usize;
        let mut ops = vec![];
        while ops.len() < n {
            if self.read(1)? == 1 {
                ops.push(Op::Lit(self.vbr(8)?));
                continue;
            }
            ops.push(match self.read(3)? {
                1 => Op::Fixed(self.vbr(5)?),
                2 => Op::Vbr(self.vbr(5)?),
                3 => Op::Array,
                4 => Op::Char6,
                5 => Op::Blob,
                _ => return None,
            });
        }
        Some(ops)
    }

    fn scalar(&mut self, op: &Op) -> Option<u64> {
        match op {
            Op::Lit(v) => Some(*v),
            Op::Fixed(w) => self.read(*w),
            Op::Vbr(w) => self.vbr(*w),
            Op::Char6 => self.read(6),
            _ => None,
        }
    }

    /// (record code, its values, its blob)
    fn record(&mut self, ops: &[Op]) -> Option<(u64, Vec<u64>, Option<Vec<u8>>)> {
        let (mut vals, mut blob, mut i) = (vec![], None, 0);
        while i < ops.len() {
            match &ops[i] {
                Op::Array => {
                    let elt = ops.get(i + 1)?;
                    for _ in 0..self.vbr(6)? {
                        vals.push(self.scalar(elt)?);
                    }
                    i += 2;
                    continue;
                }
                Op::Blob => {
                    let n = self.vbr(6)? as usize;
                    self.align32();
                    let start = self.pos >> 3;
                    blob = Some(self.d.get(start..start + n)?.to_vec());
                    self.pos = (start + n) * 8;
                    self.align32();
                }
                op => vals.push(self.scalar(op)?),
            }
            i += 1;
        }
        let rc = *vals.first()?;
        Some((rc, vals.split_off(1), blob))
    }
}

/// One diagnostic of a .dia file: (file, line, column, category)
struct Dia {
    file: u64,
    line: u64,
    column: u64,
    category: u64,
}

#[derive(Default)]
struct DiaFile {
    files: HashMap<u64, String>,
    cats: HashMap<u64, String>,
    out: Vec<Dia>,
    info: HashMap<Option<u64>, Vec<Vec<Op>>>,
}

impl DiaFile {
    /// a block's records (bid None: the top level); None when the data ends early or is not understood
    fn block(&mut self, b: &mut Bits, bid: Option<u64>, width: u64) -> Option<()> {
        let mut abbrevs = self.info.get(&bid).cloned().unwrap_or_default();
        let mut cur = None;
        while !b.done() {
            let code = b.read(width)?;
            let (rc, vals, blob) = match code {
                0 => {
                    b.align32();
                    return Some(());
                }
                1 => {
                    let sub = b.vbr(8)?;
                    let w = b.vbr(4)?;
                    b.align32();
                    b.read(32)?;
                    self.block(b, Some(sub), w)?;
                    continue;
                }
                2 => {
                    let ab = b.abbrev()?;
                    if bid == Some(0) {
                        self.info.entry(cur).or_default().push(ab);
                    } else {
                        abbrevs.push(ab);
                    }
                    continue;
                }
                3 => {
                    let rc = b.vbr(6)?;
                    let n = b.vbr(6)?;
                    let vals = (0..n).map(|_| b.vbr(6)).collect::<Option<Vec<_>>>()?;
                    (rc, vals, None)
                }
                c => b.record(abbrevs.get(c as usize - 4)?)?,
            };
            if bid == Some(0) {
                if rc == 1 {
                    cur = vals.first().copied();
                }
                continue;
            }
            let text = blob.map(|x| String::from_utf8_lossy(&x).into_owned()).unwrap_or_default();
            match (rc, vals.first()) {
                (6, Some(&v)) => drop(self.files.insert(v, text)),
                (5, Some(&v)) => drop(self.cats.insert(v, text)),
                (2, _) if vals.len() >= 7 => self.out.push(Dia { file: vals[1], line: vals[2], column: vals[3], category: vals[5] }),
                _ => {}
            }
        }
        Some(())
    }
}

/// {(file, line, column): category} of serialized diagnostics files (a task's .dia): Xcode's issue type ("Semantic
/// Issue" for clang, the diagnostic group of a Swift one: "NoUsage@https://..." -> "NoUsage")
fn dia_categories(paths: &J) -> Categories {
    let mut out = HashMap::new();
    for p in paths.as_array().into_iter().flatten().filter_map(J::as_str) {
        let Ok(data) = std::fs::read(p) else { continue };
        if !data.starts_with(b"DIAG") {
            continue;
        }
        let mut f = DiaFile::default();
        let _ = f.block(&mut Bits { d: &data[4..], pos: 0 }, None, 2);
        for d in &f.out {
            let cat = f.cats.get(&d.category).map_or("", String::as_str);
            if !cat.is_empty() {
                let file = f.files.get(&d.file).cloned().unwrap_or_default();
                out.insert((file, d.line as i64, d.column as i64), cat.split('@').next().unwrap_or("").to_string());
            }
        }
    }
    out
}

// ------------------------------------------------------------------------------------------------ the console

/// What xcodebuild prints for the build: each section of the log in order as its command ("<rule info> (in target
/// ...)", cd, the command line) and its output, a blank line after each, then its subsections; a step without a
/// command by its title ("Prepare packages")
pub fn console(log: &J) -> String {
    fn nl(s: &str) -> String {
        if s.ends_with('\n') {
            s.into()
        } else {
            format!("{s}\n")
        }
    }
    fn walk(n: &J, out: &mut String) {
        let subs = n["subsections"].as_array().filter(|s| !s.is_empty());
        match n.get("commandInvocationDetails").filter(|c| !c.is_null()) {
            None => *out += &format!("{}\n\n", st(n, "title")),
            Some(c) if subs.is_some() => {
                // (Xcode 27.2: a task with tasks of its own: its command, a blank line, its tasks, then its output
                // with the next task straight after it)
                *out += &(nl(st(c, "commandDetails")) + "\n");
                subs.into_iter().flatten().for_each(|x| walk(x, out));
                let o = st(c, "emittedOutput");
                if !o.is_empty() {
                    *out += &nl(o);
                }
                return;
            }
            Some(c) => {
                *out += &nl(st(c, "commandDetails"));
                let o = st(c, "emittedOutput");
                if !o.is_empty() {
                    *out += &nl(o);
                }
                *out += "\n";
            }
        }
        subs.into_iter().flatten().for_each(|x| walk(x, out));
    }
    let mut out = String::new();
    log["subsections"].as_array().into_iter().flatten().for_each(|s| walk(s, &mut out));
    for m in log["messages"].as_array().into_iter().flatten() {
        // diagnostics on no task
        let loc = &m["location"];
        let head = loc["path"].as_str().map(|p| format!("{p}:{}:{}: ", loc["line"].as_i64().unwrap_or(0), loc["column"].as_i64().unwrap_or(0))).unwrap_or_default();
        let t = m["type"].as_str().filter(|t| matches!(*t, "error" | "warning")).unwrap_or("note");
        out += &format!("{head}{t}: {}\n", st(m, "title"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entitlements_quoted_as_apple() {
        let t = "Entitlements:\n\n{\n    application-identifier = T.com.example.App;\n    keychain-access-groups =     (\n        T.com.example.App\n    );\n}\n/usr/bin/x";
        assert_eq!(
            apple_entitlements_text(t),
            "Entitlements:\n\n{\n    \"application-identifier\" = \"T.com.example.App\";\n    \"keychain-access-groups\" =     (\n        \"T.com.example.App\"\n    );\n}\n/usr/bin/x"
        );
    }

    #[test]
    fn log_and_console() {
        let ev: Vec<J> = serde_json::from_str(
            r#"[{"kind":"targetStarted","id":1,"name":"App","projectName":"P","_t":10.0},
                {"kind":"taskStarted","id":5,"targetID":1,"ruleInfo":"CompileSwift normal arm64","executionDescription":"Compile A.swift","commandLineDisplayString":"cd /p\nswiftc A.swift","_t":11.0},
                {"kind":"taskOutput","taskID":5,"data":"A.swift:1:1: error: bad"},
                {"kind":"error","message":"bad [#NoUsage]","locationContext":{"taskID":5,"locationType":"task"},"location":{"locationType":"path","path":"/p/A.swift","line":1,"column":1},"_t":11.5},
                {"kind":"note","message":"see here","appendToOutputStream":true,"locationContext":{"taskID":5}},
                {"kind":"taskComplete","id":5,"result":"failed","metrics":{"wcStartTime":800000000000000,"wcDuration":2000000,"utime":5},"_t":12.0},
                {"kind":"warning","message":"global one","locationContext":{"locationType":"global"},"_t":12.5}]"#,
        )
        .unwrap();
        let log = build_log(&ev, "Testing project P with scheme S", Some(9.0), Some(13.0), false);
        assert_eq!(log["subsections"].as_array().unwrap().len(), 6);
        let task = &log["subsections"][5];
        assert_eq!(task["result"], "failed");
        assert_eq!(task["commandInvocationDetails"]["commandDetails"], "CompileSwift normal arm64 (in target 'App' from project 'P')\ncd /p\nswiftc A.swift");
        assert_eq!(task["commandInvocationDetails"]["emittedOutput"], "A.swift:1:1: error: badnote: see here (in target 'App' from project 'P')\n");
        assert_eq!(task["messages"][0]["category"], "NoUsage");
        assert_eq!(task["attachments"][0]["data"], r#"{"utime":5,"stime":2000000,"maxRSS":0,"wcStartTime":800000000000000,"wcDuration":2000000}"#);
        assert_eq!(task["startTime"], 978307200.0 + 800000000.0);
        assert_eq!(failed_commands(&ev), ["CompileSwift normal arm64 (in target 'App' from project 'P')"]);
        assert_eq!(issues(&ev)[0]["message"], "Bad");
        let c = console(&log);
        assert!(c.starts_with("ComputePackagePrebuildTargetDependencyGraph\n\nPrepare packages\n\nCreateBuildRequest\n\n"));
        assert_eq!(task["messages"][1]["title"], "See here");
        assert!(c.ends_with("warning: Global one\n"));
    }
}
