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
        let Ok(v) = serde_json::from_str::<Value>(&llvm_cov(&tool, &["-format=text", "-skip-expansions"], pd, &objs)) else { continue };
        let data = &v["data"][0];
        if data.is_null() {
            continue;
        }
        // lcov's DA lines, in their order per file (several objects: the largest count)
        let mut lines: HashMap<String, indexmap::IndexMap<i64, i64>> = HashMap::new();
        let mut cur: Option<String> = None;
        for ln in llvm_cov(&tool, &["-format=lcov"], pd, &objs).lines() {
            if let Some(p) = ln.strip_prefix("SF:") {
                lines.entry(p.into()).or_default();
                cur = Some(p.into());
            } else if let (Some(da), Some(c)) = (ln.strip_prefix("DA:"), &cur) {
                let mut p = da.split(',');
                if let (Some(Ok(n)), Some(Ok(k))) = (p.next().map(str::parse::<i64>), p.next().map(str::parse::<i64>)) {
                    let e = lines.get_mut(c).unwrap().entry(n).or_insert(0);
                    *e = (*e).max(k);
                }
            }
        }
        let (empty, no_lines) = (vec![], indexmap::IndexMap::new());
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
        let Ok(v) = serde_json::from_str::<Value>(&llvm_cov(&cov, &["-format=text", "-summary-only"], &pds, &objs)) else { continue };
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
        lcov += &llvm_cov(&cov, &["-format=lcov"], &pds, &objs);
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
}
