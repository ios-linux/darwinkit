//! Code coverage (--coverage, xcodebuild -enableCodeCoverage YES): the test processes' LLVM profiles merged and
//! reported with LLVM's tools, and the result bundle's coverage as xccov reads it:
//!
//! - reportRef: an NSKeyedArchiver XCTHCodeCoverage (XCTHCodeCoverageTarget per product: name, productPath,
//!   buildableIdentifier, sourceFiles: XCTHCodeCoverageFile per file with executable / covered lines and functions);
//!   functions is an NSData: u32 count, per function <u32 covered lines, u32 executable lines, u32 first line, u32
//!   lines spanned, u64 execution count>, then the names (swift-demangle --simplified), NUL-terminated.
//! - archiveRef: action.xccovarchive (Metadata.plist, Index: u32 file count, per file u64 offset of its path in Index
//!   and u64 offset of its data in Coverage, the paths as u16 length + UTF-8; Coverage: per file u32 run count, per run
//!   a u64 (bit 63 executable, bits 48-62 length-1, low bits the count), then u32 subrange count and per subrange u32
//!   line, u32 column, u32 length (0: to the line's end), u64 count).
use super::keyed::{archive, Ns};
use super::model::{CovFile, CovLines, CovProduct, Coverage};
use super::{llvm_tool, round};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Report {
    pub report: Vec<u8>,
    pub covered: i64,
    pub executable: i64,
    /// (Coverage, Index) of action.xccovarchive
    pub archive: (Vec<u8>, Vec<u8>),
}

/// llvm-cov's segments as column stretches inside lines: per line, the stretches between segments (from the count in
/// force at column 1) whose count is not the line's; length 0 = to the end of the line
fn subranges(da: &BTreeMap<i64, i64>, segments: &[Value]) -> Vec<(i64, i64, i64, i64)> {
    let mut by_line: BTreeMap<i64, Vec<&Vec<Value>>> = BTreeMap::new();
    for sg in segments.iter().filter_map(Value::as_array) {
        by_line.entry(sg[0].as_i64().unwrap_or(0)).or_default().push(sg);
    }
    let last = da.keys().chain(by_line.keys()).copied().max().unwrap_or(0);
    let (mut out, mut active) = (vec![], None);
    for n in 1..=last {
        let segs = by_line.get(&n).map_or(&[][..], Vec::as_slice);
        if segs.is_empty() && active.is_none() {
            continue;
        }
        let mut cols: Vec<(i64, Option<i64>)> = vec![(1, active)];
        cols.extend(segs.iter().map(|sg| (sg[1].as_i64().unwrap_or(0), sg[3].as_bool().unwrap_or(false).then(|| sg[2].as_i64().unwrap_or(0)))));
        for (k, (col, cnt)) in cols.iter().enumerate() {
            let end = cols.get(k + 1).map(|x| x.0);
            if end.is_some_and(|e| e <= *col) {
                continue;
            }
            if let Some(c) = cnt.filter(|c| da.get(&n) != Some(c)) {
                out.push((n, *col, end.map_or(0, |e| e - col), c));
            }
        }
        if !segs.is_empty() {
            active = cols.last().unwrap().1;
        }
    }
    out
}

/// One source file's part of the archive's Coverage file: its lines 1..last as runs, then the subranges
fn line_runs(da: &BTreeMap<i64, i64>, subs: &[(i64, i64, i64, i64)]) -> Vec<u8> {
    let mut runs: Vec<((bool, i64), u64)> = vec![];
    for n in 1..=da.keys().max().copied().unwrap_or(0) {
        let key = (da.contains_key(&n), da.get(&n).copied().unwrap_or(0));
        match runs.last_mut() {
            Some((k, len)) if *k == key && *len < 0x8000 => *len += 1,
            _ => runs.push((key, 1)),
        }
    }
    let mut b = (runs.len() as u32).to_le_bytes().to_vec();
    for ((ex, cnt), len) in runs {
        b.extend((if ex { 1u64 << 63 } else { 0 } | (len - 1) << 48 | (cnt as u64).min((1 << 48) - 1)).to_le_bytes());
    }
    b.extend((subs.len() as u32).to_le_bytes());
    for (n, col, ln, cnt) in subs {
        b.extend((*n as u32).to_le_bytes());
        b.extend((*col as u32).to_le_bytes());
        b.extend((*ln as u32).to_le_bytes());
        b.extend((*cnt as u64).to_le_bytes());
    }
    b
}

fn coverage_archive(per_file: &BTreeMap<String, BTreeMap<i64, i64>>, segs: &HashMap<String, Vec<Value>>) -> (Vec<u8>, Vec<u8>) {
    let mut cov = vec![];
    let mut offs = vec![];
    for (p, da) in per_file {
        offs.push(cov.len() as u64);
        cov.extend(line_runs(da, &subranges(da, segs.get(p).map(Vec::as_slice).unwrap_or(&[]))));
    }
    let mut idx = (per_file.len() as u32).to_le_bytes().to_vec();
    let mut at = 4 + 16 * per_file.len() as u64;
    for (p, o) in per_file.keys().zip(&offs) {
        idx.extend(at.to_le_bytes());
        idx.extend(o.to_le_bytes());
        at += 2 + p.len() as u64;
    }
    for p in per_file.keys() {
        idx.extend((p.len() as u16).to_le_bytes());
        idx.extend(p.as_bytes());
    }
    (cov, idx)
}

/// A line's count in one function, from that function's own code regions ([line, col, end line, end col, count, file,
/// expanded file, kind]): the largest count of its regions starting on the line, else its innermost region's over it
fn function_line_count(regs: &[&Vec<Value>], n: i64) -> i64 {
    let g = |x: &Vec<Value>, k: usize| x.get(k).and_then(Value::as_i64).unwrap_or(0);
    let code: Vec<&&Vec<Value>> = regs.iter().filter(|x| x.len() < 8 || g(x, 7) == 0).collect();
    if let Some(m) = code.iter().filter(|x| g(x, 0) == n).map(|x| g(x, 4)).max() {
        return m;
    }
    code.iter().filter(|x| g(x, 0) <= n && n <= g(x, 2)).min_by_key(|x| (g(x, 2) - g(x, 0), -g(x, 1))).map_or(0, |x| g(x, 4))
}

fn llvm_cov(tool: &Path, args: &[&str], pd: &str, objs: &[String]) -> String {
    let o = Command::new(tool).arg("export").args(args).arg("-instr-profile").arg(pd).args(objs).output();
    o.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

fn objects(bins: &[String]) -> Vec<String> {
    bins.iter().enumerate().flat_map(|(k, b)| if k == 0 { vec![b.clone()] } else { vec!["-object".into(), b.clone()] }).collect()
}

/// Computes per-line execution counts (`DA:<line>,<count>`) directly from `llvm-cov export -format=text`
/// file `segments` (`[line, col, count, has_count, is_region_entry, is_gap_region?]`), implementing
/// LLVM's `LineCoverageStats` mapping in-process so a second `llvm-cov export -format=lcov` pass is
/// never needed (`OPT-O2-1`, #125).
pub fn da_lines_from_segments(segments: &[Value]) -> indexmap::IndexMap<i64, i64> {
    #[derive(Clone, Copy)]
    struct Seg {
        col: i64,
        count: i64,
        has_count: bool,
        is_region_entry: bool,
        is_gap: bool,
    }

    let mut by_line: BTreeMap<i64, Vec<Seg>> = BTreeMap::new();
    for sg in segments.iter().filter_map(Value::as_array) {
        if sg.len() < 5 {
            continue;
        }
        let line = sg[0].as_i64().unwrap_or(0);
        if line <= 0 {
            continue;
        }
        by_line.entry(line).or_default().push(Seg {
            col: sg[1].as_i64().unwrap_or(0),
            count: sg[2].as_i64().unwrap_or(0),
            has_count: sg[3].as_bool().unwrap_or(false),
            is_region_entry: sg[4].as_bool().unwrap_or(false),
            is_gap: sg.get(5).and_then(Value::as_bool).unwrap_or(false),
        });
    }

    let mut out = indexmap::IndexMap::new();
    let mut wrapped: Option<Seg> = None;
    let mut prev_line: Option<i64> = None;

    for (line, segs) in by_line {
        // Fill interior lines between `prev_line` and `line` carried by an active non-gap region.
        if let (Some(prev), Some(w)) = (prev_line, wrapped) {
            if w.has_count && !w.is_gap {
                for mid in (prev + 1)..line {
                    out.insert(mid, w.count);
                }
            }
        }

        // LLVM `LineCoverageStats` parity (`llvm/lib/ProfileData/Coverage/CoverageMapping.cpp`):
        // 1. Suppress `wrapped` when a segment replaces column 1 OR when the line starts with a
        //    skipped region entry (`!has_count && is_region_entry`, even when indented at col > 1).
        // 2. Only fold `LineSegments` where `!is_gap && has_count && is_region_entry` so non-entry
        //    restoration segments (closing `}` of uncovered branches or gap-region exits) never
        //    mark uncovered/unmapped lines as covered.
        let starts_at_col1 = segs.first().is_some_and(|s| s.col == 1);
        let starts_skipped = segs.first().is_some_and(|s| !s.has_count && s.is_region_entry);
        let mut line_count: Option<i64> = None;
        if !starts_at_col1 && !starts_skipped {
            if let Some(w) = wrapped {
                if w.has_count && !w.is_gap {
                    line_count = Some(w.count);
                }
            }
        }
        for s in &segs {
            if !s.is_gap && s.has_count && s.is_region_entry {
                line_count = Some(match line_count {
                    Some(cur) => cur.max(s.count),
                    None => s.count,
                });
            }
        }
        if let Some(c) = line_count {
            out.insert(line, c);
        }

        wrapped = segs.last().copied();
        prev_line = Some(line);
    }

    out
}

/// Synthesizes LCOV text (`SF:`, `FN:`, `FNDA:`, `FNF:`, `FNH:`, `DA:`, `LF:`, `LH:`, `end_of_record`)
/// directly from one `llvm-cov export -format=text -skip-expansions` `data[0]` object, eliminating
/// the redundant second `llvm-cov export -format=lcov` process invocation (`OPT-O2-1`, #125).
pub fn lcov_from_export_json(data: &Value) -> String {
    let empty = vec![];
    let funcs_all = data["functions"].as_array().unwrap_or(&empty);
    let files = data["files"].as_array().unwrap_or(&empty);
    let mut out = String::new();

    // Group functions by their primary filename (first element of `filenames` with region file_id == 0).
    let mut funcs_by_file: HashMap<&str, Vec<(i64, &str, i64)>> = HashMap::new();
    for fn_ in funcs_all {
        let Some(fname) = fn_["filenames"].as_array().and_then(|a| a.first()).and_then(Value::as_str) else {
            continue;
        };
        let Some(regions) = fn_["regions"].as_array().filter(|r| !r.is_empty()) else {
            continue;
        };
        let first_line = regions
            .iter()
            .filter_map(Value::as_array)
            .filter(|r| r.get(5).and_then(Value::as_i64) == Some(0))
            .filter_map(|r| r.first().and_then(Value::as_i64))
            .min();
        let Some(line) = first_line else { continue };
        let name = fn_["name"].as_str().unwrap_or("");
        let count = fn_["count"].as_i64().unwrap_or(0);
        funcs_by_file.entry(fname).or_default().push((line, name, count));
    }

    for f in files {
        let Some(fname) = f["filename"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        out.push_str("SF:");
        out.push_str(fname);
        out.push('\n');

        let fns = funcs_by_file.get(fname).map(Vec::as_slice).unwrap_or(&[]);
        for (line, name, _) in fns {
            out.push_str(&format!("FN:{line},{name}\n"));
        }
        let mut fnh = 0usize;
        for (_, name, count) in fns {
            if *count > 0 {
                fnh += 1;
            }
            out.push_str(&format!("FNDA:{count},{name}\n"));
        }
        out.push_str(&format!("FNF:{}\nFNH:{fnh}\n", fns.len()));

        let da = da_lines_from_segments(f["segments"].as_array().unwrap_or(&empty));
        let mut lh = 0usize;
        for (line, count) in &da {
            if *count > 0 {
                lh += 1;
            }
            out.push_str(&format!("DA:{line},{count}\n"));
        }
        out.push_str(&format!("LF:{}\nLH:{lh}\nend_of_record\n", da.len()));
    }
    out
}

/// The result bundle's coverage report and archive from a run's coverage (its profdata and products' binaries), as
/// xccov reports them; None without the tools or data
pub fn report(cov: &Coverage) -> Option<Report> {
    let pd = cov.profdata.as_deref().filter(|p| Path::new(p).is_file())?;
    let tool = llvm_tool("llvm-cov")?;
    let (mut targets, mut tot_c, mut tot_n) = (vec![], 0, 0);
    let mut per_file: BTreeMap<String, BTreeMap<i64, i64>> = BTreeMap::new();
    let mut segs: HashMap<String, Vec<Value>> = HashMap::new();
    for prod in &cov.products {
        let bins: Vec<String> = prod.binaries.iter().filter(|b| Path::new(b).is_file()).cloned().collect();
        if bins.is_empty() {
            continue;
        }
        let objs = objects(&bins);
        // OPT-O2-1 (#125): single `llvm-cov export -format=text -skip-expansions` pass per product
        // (eliminating the redundant `-format=lcov` invocation by computing DA lines from `segments`).
        let Ok(v) = serde_json::from_str::<Value>(&llvm_cov(&tool, &["-format=text", "-skip-expansions"], pd, &objs)) else { continue };
        let data = &v["data"][0];
        if data.is_null() {
            continue;
        }
        let empty = vec![];
        let mut lines: HashMap<String, indexmap::IndexMap<i64, i64>> = HashMap::new();
        for f in data["files"].as_array().unwrap_or(&empty) {
            let Some(fname) = f["filename"].as_str() else { continue };
            let file_da = da_lines_from_segments(f["segments"].as_array().unwrap_or(&empty));
            let entry = lines.entry(fname.to_string()).or_default();
            for (n, k) in file_da {
                let c = entry.entry(n).or_insert(0);
                *c = (*c).max(k);
            }
        }
        let no_lines = indexmap::IndexMap::new();
        let funcs_all = data["functions"].as_array().unwrap_or(&empty);
        let names: Vec<String> = funcs_all.iter().filter_map(|f| f["name"].as_str().map(String::from)).collect();
        let names = super::demangle(&names);
        let mut files_v: Vec<&Value> = data["files"].as_array().unwrap_or(&empty).iter().collect();
        files_v.sort_by(|a, b| a["filename"].as_str().cmp(&b["filename"].as_str()));
        let (mut files, mut pc, mut pn) = (vec![], 0, 0);
        for f in files_v {
            let fname = f["filename"].as_str().unwrap_or("").to_string();
            let da = lines.get(&fname).unwrap_or(&no_lines);
            segs.entry(fname.clone()).or_insert_with(|| f["segments"].as_array().cloned().unwrap_or_default());
            let merged = per_file.entry(fname.clone()).or_default();
            for (n, c) in da {
                *merged.entry(*n).or_insert(0) += c;
            }
            let mut funcs = vec![];
            for fn_ in funcs_all {
                let first_file = fn_["filenames"].as_array().and_then(|f| f.first()).and_then(Value::as_str);
                let Some(regions) = fn_["regions"].as_array().filter(|r| !r.is_empty() && first_file == Some(fname.as_str())) else { continue };
                let regs: Vec<&Vec<Value>> = regions.iter().filter_map(Value::as_array).filter(|x| x.get(5).and_then(Value::as_i64) == Some(0)).collect();
                if regs.is_empty() {
                    continue;
                }
                let first = regs.iter().map(|x| x[0].as_i64().unwrap_or(0)).min().unwrap_or(0);
                let last = regs.iter().map(|x| x[2].as_i64().unwrap_or(0)).max().unwrap_or(0);
                let ex: Vec<i64> = da.keys().copied().filter(|n| first <= *n && *n <= last).collect();
                let name = fn_["name"].as_str().unwrap_or("");
                funcs.push((
                    names.get(name).cloned().unwrap_or(name.into()),
                    first,
                    last - first + 1,
                    fn_["count"].as_i64().unwrap_or(0),
                    ex.len(),
                    ex.iter().filter(|n| function_line_count(&regs, **n) > 0).count(),
                ));
            }
            funcs.sort_by_key(|f| f.1); // (stable: llvm-cov's order within a line, as xccov's)
            let mut blob = (funcs.len() as u32).to_le_bytes().to_vec();
            for (_, line, span, count, ex, covered) in &funcs {
                for x in [*covered as u32, *ex as u32, *line as u32, *span as u32] {
                    blob.extend(x.to_le_bytes());
                }
                blob.extend((*count as u64).to_le_bytes());
            }
            for (name, ..) in &funcs {
                blob.extend(name.as_bytes());
                blob.push(0);
            }
            let (c, n) = (f["summary"]["lines"]["covered"].as_i64().unwrap_or(0), f["summary"]["lines"]["count"].as_i64().unwrap_or(0));
            files.push(Ns::Obj(
                &["XCTHCodeCoverageFile", "XCTHCoverageDataContainer", "NSObject"],
                vec![
                    ("coveredLines", Ns::Int(c)),
                    ("functions", Ns::Data(blob)),
                    ("documentLocation", fname.clone().into()),
                    ("name", super::file_name(&fname).into()),
                    ("executableLines", Ns::Int(n)),
                ],
            ));
            pc += c;
            pn += n;
        }
        let main = bins[0].strip_suffix(".debug.dylib").unwrap_or(&bins[0]).to_string();
        targets.push(Ns::Obj(
            &["XCTHCodeCoverageTarget", "XCTHCoverageDataContainer", "NSObject"],
            vec![
                ("productPath", main.into()),
                ("coveredLines", Ns::Int(pc)),
                ("buildableIdentifier", format!("{}:primary", prod.name).into()),
                ("sourceFiles", Ns::MutArray(files)),
                ("name", prod.name.clone().into()),
                ("executableLines", Ns::Int(pn)),
            ],
        ));
        tot_c += pc;
        tot_n += pn;
    }
    if targets.is_empty() {
        return None;
    }
    let root = Ns::Obj(
        &["XCTHCodeCoverage", "XCTHCoverageDataContainer", "NSObject"],
        vec![
            ("coveredLines", Ns::Int(tot_c)),
            ("creationErrors", Ns::Array(vec![])),
            ("name", super::writer::uid(&[&"coverage", &pd]).into()),
            ("executableLines", Ns::Int(tot_n)),
            ("buildableCoverageObjects", Ns::Array(targets)),
        ],
    );
    Some(Report { report: archive(&root), covered: tot_c, executable: tot_n, archive: coverage_archive(&per_file, &segs) })
}

/// os.walk's order: a directory's files, then its subdirectories (each in readdir order)
pub fn walk(d: &Path, skip: &dyn Fn(&str) -> bool, out: &mut Vec<PathBuf>) {
    let ents: Vec<std::fs::DirEntry> = std::fs::read_dir(d).into_iter().flatten().flatten().collect();
    let (dirs, files): (Vec<_>, Vec<_>) = ents.into_iter().partition(|e| e.file_type().is_ok_and(|t| t.is_dir()) || (e.path().is_dir() && !e.file_type().is_ok_and(|t| t.is_symlink())));
    out.extend(files.iter().map(|e| e.path()));
    for e in dirs {
        if !skip(&e.file_name().to_string_lossy()) {
            walk(&e.path(), skip, out);
        }
    }
}

/// Mach-O files under the products with coverage mapping (__llvm_covmap), by product (the innermost bundle)
fn covered_binaries(root: &Path) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let objdump = llvm_tool("llvm-objdump");
    let mut files = vec![];
    walk(root, &|n| [".dSYM", ".swiftmodule", "_CodeSignature"].iter().any(|s| n.ends_with(s)), &mut files);
    let bundle = |x: &str| [".app", ".xctest", ".framework", ".appex"].iter().any(|s| x.ends_with(s));
    for p in files {
        let mut head = [0u8; 4];
        if std::fs::File::open(&p).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head)).is_err() || !matches!(head, [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe]) {
            continue;
        }
        let Some(od) = &objdump else { continue };
        let o = Command::new(od).args(["--macho", "--section-headers"]).arg(&p).output();
        if !o.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("__llvm_covmap")) {
            continue;
        }
        let rel: Vec<String> = p.strip_prefix(root).unwrap_or(&p).iter().map(|x| x.to_string_lossy().into_owned()).collect();
        let first = rel.iter().find(|x| bundle(x)).cloned().unwrap_or_else(|| rel.last().cloned().unwrap_or_default());
        // a test bundle inside its app is its own product, as in xccov
        let inner = rel[..rel.len().saturating_sub(1)].iter().rev().find(|x| bundle(x)).cloned();
        out.entry(inner.unwrap_or(first)).or_default().push(p.display().to_string());
    }
    out
}

/// The products a test plan's code coverage reports (its CodeCoverageBuildableInfos with IncludeInReport); None: all
pub fn report_products(xctestrun: Option<&str>) -> Option<Vec<String>> {
    let d = plist::Value::from_file(xctestrun?).ok()?.into_dictionary()?;
    let infos = d.get("CodeCoverageBuildableInfos")?.as_array().filter(|a| !a.is_empty())?;
    Some(
        infos
            .iter()
            .filter_map(|i| i.as_dictionary())
            .filter(|i| i.get("IncludeInReport").and_then(|v| v.as_boolean()) == Some(true))
            .filter_map(|i| i.get("Name")?.as_string().map(String::from))
            .collect(),
    )
}

/// Merges the test processes' profiles and reports line coverage per product and file, as xccov view --report
pub fn collect(profraw: &Path, root: &Path, out: &Path, say: &mut dyn FnMut(&str), include: Option<&[String]>) -> Coverage {
    let _ = std::fs::create_dir_all(out);
    let mut raws: Vec<PathBuf> = std::fs::read_dir(profraw).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "profraw")).collect();
    raws.sort();
    let mut res = Coverage::default();
    if raws.is_empty() {
        say("\ncoverage: no profiles were written (built without coverage? CLANG_COVERAGE_MAPPING=YES)");
        res.error = Some("no profiles".into());
        return res;
    }
    let (Some(profdata), Some(cov)) = (llvm_tool("llvm-profdata"), llvm_tool("llvm-cov")) else {
        res.error = Some("llvm-profdata / llvm-cov not found".into());
        say("\ncoverage: llvm-profdata / llvm-cov not found");
        return res;
    };
    let pd = out.join("Coverage.profdata");
    // Xcode's action log: the profiles, the merge with llvm-profdata's version, times
    res.profiles = Some(raws.len() as i64);
    res.started = Some(round(super::now(), 3));
    let v = Command::new(&profdata).arg("--version").output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    res.profdata_version = regex_lite::Regex::new(r"version\s+(\S+)").unwrap().captures(&v).map(|c| c[1].to_string());
    let r = Command::new(&profdata).args(["merge", "-sparse", "-o"]).arg(&pd).args(&raws).output();
    res.merged = Some(round(super::now(), 3));
    match r {
        Ok(o) if o.status.success() => {}
        r => {
            let err = r.map(|o| String::from_utf8_lossy(&o.stderr).trim().lines().last().unwrap_or("failed").to_string()).unwrap_or_else(|e| e.to_string());
            res.error = Some(format!("llvm-profdata merge: {err}"));
            say(&format!("\ncoverage: {}", res.error.as_deref().unwrap_or("")));
            return res;
        }
    }
    let pds = pd.display().to_string();
    res.profdata = Some(pds.clone());
    let (mut lcov, mut tot_c, mut tot_n) = (String::new(), 0, 0);
    for (product, bins) in covered_binaries(root) {
        if include.is_some_and(|inc| !inc.contains(&product)) {
            continue; // (not one of the test plan's code coverage targets)
        }
        let objs = objects(&bins);
        // OPT-O2-1 (#125): single `llvm-cov export -format=text -skip-expansions` pass per product
        // produces both the per-file/product summary AND the LCOV text in-process.
        let Ok(v) = serde_json::from_str::<Value>(&llvm_cov(&cov, &["-format=text", "-skip-expansions"], &pds, &objs)) else { continue };
        let data = &v["data"][0];
        if data.is_null() {
            continue;
        }
        let num = |x: &Value| (x["covered"].as_i64().unwrap_or(0), x["count"].as_i64().unwrap_or(0), round(x["percent"].as_f64().unwrap_or(0.0), 2));
        let mut files: Vec<CovFile> = data["files"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| {
                let (c, n, p) = num(&f["summary"]["lines"]);
                CovFile { file: f["filename"].as_str().unwrap_or("").into(), covered: c, executable: n, percent: p }
            })
            .collect();
        files.sort_by(|a, b| a.file.cmp(&b.file));
        let (c, n, p) = num(&data["totals"]["lines"]);
        res.products.push(CovProduct { name: product, binaries: bins, covered: c, executable: n, percent: p, files });
        tot_c += c;
        tot_n += n;
        lcov += &lcov_from_export_json(data);
    }
    res.lines = CovLines { covered: tot_c, executable: tot_n, percent: if tot_n != 0 { round(100.0 * tot_c as f64 / tot_n as f64, 2) } else { 0.0 } };
    res.finished = Some(round(super::now(), 3));
    let _ = std::fs::write(out.join("lcov.info"), lcov);
    let _ = std::fs::write(out.join("coverage.json"), serde_json::to_string_pretty(&res).unwrap_or_default());
    let mut lines = vec![format!("{:<70} Coverage", "Name"), format!("{} {}", "-".repeat(70), "-".repeat(15))];
    for p in &res.products {
        lines.push(format!("{:<70} {:.2}% ({}/{})", p.name, p.percent, p.covered, p.executable));
        lines.extend(p.files.iter().map(|f| format!("    {:<66} {:.2}% ({}/{})", f.file, f.percent, f.covered, f.executable)));
    }
    let _ = std::fs::write(out.join("report.txt"), lines.join("\n") + "\n");
    say(&format!("\nCode coverage ({}):\n{}", out.display(), lines.join("\n")));
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_and_subranges() {
        let da: BTreeMap<i64, i64> = [(1, 2), (2, 2), (4, 0)].into();
        let b = line_runs(&da, &[]);
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 3);
        assert_eq!(u64::from_le_bytes(b[4..12].try_into().unwrap()), 1 << 63 | 1 << 48 | 2);
        let segs: Vec<Value> = serde_json::from_str("[[1,1,2,true,true,false],[1,5,0,true,true,false],[1,9,2,true,false,false]]").unwrap();
        assert_eq!(subranges(&da, &segs), vec![(1, 5, 4, 0), (3, 1, 0, 2), (4, 1, 0, 2)]);
        // (the Python writer's)
    }

    #[test]
    fn single_pass_da_lines_and_lcov_from_export_json() {
        // Multi-line function with wrapped body (lines 1-3, count 2), unmapped comment line 4,
        // unexecuted branch on line 6 starting at col 1 (count 0), gap region on line 7,
        // and closing region at col 1 on line 8 (unmapped).
        let data: Value = serde_json::json!({
            "files": [{
                "filename": "/src/App.swift",
                "segments": [
                    [1, 1, 2, true, true, false],
                    [1, 5, 0, true, true, false],
                    [1, 9, 2, true, false, false],
                    [3, 2, 0, false, false, false],
                    [5, 1, 5, true, true, false],
                    [6, 1, 0, true, true, false],
                    [7, 1, 0, true, false, true],
                    [8, 1, 0, false, false, false]
                ]
            }],
            "functions": [
                {
                    "name": "coveredFn",
                    "count": 2,
                    "filenames": ["/src/App.swift"],
                    "regions": [[1, 1, 3, 2, 2, 0, 0, 0]]
                },
                {
                    "name": "uncoveredFn",
                    "count": 0,
                    "filenames": ["/src/App.swift"],
                    "regions": [[6, 1, 6, 10, 0, 0, 0, 0]]
                }
            ]
        });

        let segs = data["files"][0]["segments"].as_array().unwrap();
        let da = da_lines_from_segments(segs);
        let pairs: Vec<(i64, i64)> = da.into_iter().collect();
        assert_eq!(pairs, vec![(1, 2), (2, 2), (3, 2), (5, 5), (6, 0)]);

        let lcov = lcov_from_export_json(&data);
        let expected = "\
SF:/src/App.swift
FN:1,coveredFn
FN:6,uncoveredFn
FNDA:2,coveredFn
FNDA:0,uncoveredFn
FNF:2
FNH:1
DA:1,2
DA:2,2
DA:3,2
DA:5,5
DA:6,0
LF:5
LH:4
end_of_record
";
        assert_eq!(lcov, expected);
    }

    #[test]
    fn da_lines_llvm_parity_for_uncovered_close_brace_gap_exit_and_indented_skipped() {
        // 1) Uncovered branch closing `}` at col 2 restoring outer count 5 (non-entry):
        //    line 10 starts covered (5) then enters uncovered branch (0), line 11 inherits 0,
        //    line 12 closing `}` has non-entry restoration `[12, 2, 5, true, false, false]` -> MUST stay 0!
        // 2) Gap-region exit line:
        //    line 20 enters gap region `[20, 10, 0, true, false, true]`,
        //    line 21 restores outer count `[21, 2, 5, true, false, false]` (non-entry) -> MUST stay unmapped!
        // 3) Indented skipped region (`col > 1`):
        //    line 30 is covered (5), line 31 begins skipped region at col 5 `[31, 5, 0, false, true, false]`
        //    -> `wrapped` MUST be suppressed so line 31 is unmapped!
        let segs: Vec<Value> = serde_json::from_value(serde_json::json!([
            [10, 1, 5, true, true, false],
            [10, 12, 0, true, true, false],
            [12, 2, 5, true, false, false],
            [13, 1, 0, false, false, false],
            [20, 1, 5, true, true, false],
            [20, 10, 0, true, false, true],
            [21, 2, 5, true, false, false],
            [22, 1, 0, false, false, false],
            [30, 1, 5, true, true, false],
            [31, 5, 0, false, true, false],
            [32, 1, 0, false, false, false]
        ]))
        .unwrap();

        let da = da_lines_from_segments(&segs);
        assert_eq!(da.get(&10), Some(&5));
        assert_eq!(da.get(&11), Some(&0));
        assert_eq!(da.get(&12), Some(&0), "closing brace of uncovered branch must stay count=0");
        assert_eq!(da.get(&20), Some(&5));
        assert_eq!(da.get(&21), None, "gap-region non-entry exit line must stay unmapped");
        assert_eq!(da.get(&30), Some(&5));
        assert_eq!(da.get(&31), None, "indented skipped region (col > 1) must suppress wrapped count");
    }
}
