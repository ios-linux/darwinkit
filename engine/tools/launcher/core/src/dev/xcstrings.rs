//! xcstringstool for Swift Build: String Catalogs (.xcstrings) compiled to .strings / .stringsdict per language, and
//! `generate-symbols --language swift`, as Apple's xcstringstool from Xcode 27 writes them (checked file by file
//! against it): the same tables, plural rules, positional arguments, diagnostics and generated Swift. The plists are
//! the bytes the Python original wrote (plistlib, pyplist.rs).
use super::py::{repr_f64, repr_list};
use super::pyplist::V;
use clap::Parser;
use indexmap::IndexMap;
use regex_lite::{Captures, Regex};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// A format argument: (label, variable, Swift type, specifier)
type Arg = (Option<String>, String, &'static str, String);

/// A JSON value with its object keys in document order (Python's json)
#[derive(serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
enum J {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<J>),
    Obj(IndexMap<String, J>),
}

type Map = IndexMap<String, J>;

/// A failure the original did not handle (it exits 1 with a traceback)
struct Crash(String);

type R<T> = Result<T, Crash>;

fn crash<T>(m: impl Into<String>) -> R<T> {
    Err(Crash(m.into()))
}

impl J {
    fn obj(&self) -> R<&Map> {
        match self {
            J::Obj(m) => Ok(m),
            _ => crash("'object' has no attribute 'get'"),
        }
    }

    /// `key in value`
    fn has(&self, k: &str) -> R<bool> {
        Ok(match self {
            J::Obj(m) => m.contains_key(k),
            J::Str(s) => s.contains(k),
            J::Arr(a) => a.contains(&J::Str(k.into())),
            _ => return crash("argument of type is not iterable"),
        })
    }

    /// `value.get(key)` (None for a missing key or null)
    fn get(&self, k: &str) -> R<Option<&J>> {
        Ok(self.obj()?.get(k).filter(|v| **v != J::Null))
    }

    fn as_str(&self) -> Option<&str> {
        if let J::Str(s) = self {
            Some(s)
        } else {
            None
        }
    }

    fn truthy(&self) -> bool {
        match self {
            J::Null => false,
            J::Bool(b) => *b,
            J::Int(i) => *i != 0,
            J::Float(f) => *f != 0.0,
            J::Str(s) => !s.is_empty(),
            J::Arr(a) => !a.is_empty(),
            J::Obj(m) => !m.is_empty(),
        }
    }

    /// `str(value)`
    fn text(&self) -> String {
        match self {
            J::Null => "None".into(),
            J::Bool(b) => if *b { "True" } else { "False" }.into(),
            J::Int(i) => i.to_string(),
            J::Float(f) => repr_f64(*f),
            J::Str(s) => s.clone(),
            other => format!("{other:?}"),
        }
    }

    fn plist(&self) -> R<V> {
        Ok(match self {
            J::Null => return crash("unsupported type: <class 'NoneType'>"),
            J::Bool(b) => V::Bool(*b),
            J::Int(i) => V::Int(*i),
            J::Float(f) => V::Real(*f),
            J::Str(s) => V::Str(s.clone()),
            J::Arr(a) => V::Array(a.iter().map(J::plist).collect::<R<_>>()?),
            J::Obj(m) => V::Dict(m.iter().map(|(k, v)| Ok((k.clone(), v.plist()?))).collect::<R<_>>()?),
        })
    }
}

/// `(d.get(k) or {})`
fn get_or_empty<'a>(j: &'a J, k: &str, empty: &'a J) -> R<&'a J> {
    Ok(j.get(k)?.filter(|v| v.truthy()).unwrap_or(empty))
}

const CONV: &str = "[@dDiuUxXoOfeEgGcCsSpaA]";
const LEN: &str = "(hh|h|ll|l|q|z|t|j|L)";
static FORMAT_SPEC: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"%(?:\d+\$)?[-+ #0]*\d*(?:\.\d+)?(?:\([^)]*\))?{LEN}?({CONV})")).unwrap());
static NUMERIC_SPEC: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"%(?:\d+\$)?[-+ #0]*\d*(?:\.\d+)?(?:\([^)]*\))?{LEN}?([dDiuUxXoOfeEgGaA])")).unwrap());
static NAMED_SPEC: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(%(?:\d+\$)?[-+ #0]*\d*)\([^)]*\)((?:hh|h|ll|l|q|z|t|j|L)?{CONV})")).unwrap());
static NAMED_IN_CASE: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"%(\d+\$)?[-+ #0]*\d*\(([^)]*)\)((?:hh|h|ll|l|q|z|t|j|L)?{CONV})")).unwrap());
static SYMBOL_SPEC: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"%(\d+\$)?([-+ #0]*\d*(?:\.\d+)?){LEN}?({CONV})")).unwrap());
static POSITION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"%(\d+)\$").unwrap());
static NAMED_ARG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"%(\d+\$)?[-+ #0]*\d*\(([^)]*)\)").unwrap());
static CONV_AFTER_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^(?:hh|h|ll|l|q|z|t|j|L)?{CONV}")).unwrap());
static NAMED_BARE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"%\([^)]*\)").unwrap());
static LEN_CONV: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^{LEN}?({CONV})$")).unwrap());

/// NSStringFormatValueTypeKey: the first numeric format specifier of a text
fn value_type(text: &str) -> Option<String> {
    FORMAT_SPEC.captures_iter(&text.replace("%%", "")).find(|m| &m[2] != "@").map(|m| format!("{}{}", m.get(1).map_or("", |g| g.as_str()), &m[2]))
}

/// A localization's stringUnit value; plain strings lose the names of printf-style named arguments
fn unit_value(node: &J, strip: bool) -> R<Option<J>> {
    let empty = J::Obj(Map::new());
    let v = node.get("stringUnit")?.unwrap_or(&empty).get("value")?;
    Ok(v.map(|v| match v {
        J::Str(s) if strip => J::Str(NAMED_SPEC.replace_all(s, "${1}${2}").into_owned()),
        v => v.clone(),
    }))
}

fn unit_str(node: &J) -> R<String> {
    match unit_value(node, true)? {
        Some(J::Str(s)) => Ok(s),
        Some(v) if v.truthy() => crash("object has no attribute 'replace'"),
        _ => Ok(String::new()),
    }
}

/// One level of plural or device variations as a stringsdict rule, nesting included: (kind, cases)
fn rule(variations: &J, strip: bool) -> R<(Option<&'static str>, Map)> {
    for kind in ["plural", "device"] {
        if variations.has(kind)? {
            let mut cases = Map::new();
            for (c, n) in variations.obj()?[kind].obj()? {
                if let Some(v) = rendered(n, strip)? {
                    cases.insert(c.clone(), v);
                }
            }
            return Ok((Some(kind), cases));
        }
    }
    Ok((None, Map::new()))
}

fn rendered(node: &J, strip: bool) -> R<Option<J>> {
    if node.has("variations")? {
        return Ok(entry_for(node, None, None)?.0);
    }
    unit_value(node, strip)
}

fn plural_dict(cases: Map, fmt: J) -> J {
    let mut d = Map::new();
    d.insert("NSStringFormatSpecTypeKey".into(), J::Str("NSStringPluralRuleType".into()));
    d.insert("NSStringFormatValueTypeKey".into(), fmt);
    d.extend(cases);
    J::Obj(d)
}

/// Apple numbers the printf-style named arguments of a plural localization in order of first appearance: explicit
/// %1$(count)lld keeps its position and loses the name; bare named arguments take the next free position; a lone bare
/// count stays unnumbered (%lld); a named argument without a conversion stays verbatim but still takes a position. The
/// format key points at the count argument's position (%2$#@value@). Returns (cases, format key, count name).
fn positionalize(cases: Map, count_name: Option<String>) -> (Map, String, Option<String>) {
    let texts: Vec<&str> = cases.values().filter_map(J::as_str).collect();
    let used: Vec<u128> = texts.iter().flat_map(|t| POSITION.captures_iter(t).map(|m| m[1].parse().unwrap_or(u128::MAX)).collect::<Vec<_>>()).collect();
    // name -> (position, spec, bare)
    let mut names: IndexMap<String, (u128, Option<String>, bool)> = IndexMap::new();
    for t in &texts {
        for m in NAMED_ARG.captures_iter(t) {
            let name = m[2].to_string();
            if names.contains_key(&name) {
                continue;
            }
            let spec = CONV_AFTER_NAME.find(&t[m.get(0).unwrap().end()..]).map(|c| c.as_str().to_string());
            let mut nxt = 1;
            while used.contains(&nxt) || names.values().any(|(p, _, _)| *p == nxt) {
                nxt += 1;
            }
            names.insert(name, (nxt, spec, m.get(1).is_none()));
        }
    }
    let count_name = count_name.or_else(|| names.iter().find(|(_, (_, s, _))| s.as_ref().is_some_and(|s| s.ends_with(|c| "dDiuUxXoO".contains(c)))).map(|(n, _)| n.clone()));
    let map_strs = |cases: Map, f: &dyn Fn(&str) -> String| cases.into_iter().map(|(c, v)| (c, if let J::Str(s) = &v { J::Str(f(s)) } else { v })).collect::<Map>();
    if names.len() == 1 && used.is_empty() {
        // a single argument is never numbered: a converted count is stripped (%(boostCount)lld -> %lld)
        let spec = count_name.as_ref().and_then(|c| names.get(c)).and_then(|n| n.1.clone());
        let cases = match spec {
            Some(sp) => map_strs(cases, &|s| NAMED_IN_CASE.replace_all(s, regex_lite::NoExpand(&format!("%{sp}"))).into_owned()),
            None => cases,
        };
        return (cases, "%#@value@".into(), count_name);
    }
    let rewrite = |text: &str| {
        NAMED_IN_CASE
            .replace_all(text, |m: &Captures| match m.get(1) {
                Some(p) => format!("%{}{}", p.as_str(), &m[3]),
                None => match names.get(&m[2]) {
                    Some((p, Some(sp), _)) => format!("%{p}${sp}"),
                    _ => m[0].to_string(),
                },
            })
            .into_owned()
    };
    let cases = map_strs(cases, &rewrite);
    // a synthesized (bare) count position lands in the format key; an explicit one is already in the text
    match count_name.as_ref().and_then(|c| names.get(c)) {
        Some((p, _, true)) => (cases, format!("%{p}$#@value@"), count_name),
        _ => (cases, "%#@value@".into(), count_name),
    }
}

/// The stringsdict value of a localization with variations or substitutions (else None), and its count name
fn entry_for(loc: &J, fallback: Option<&J>, src_count: Option<String>) -> R<(Option<J>, Option<String>)> {
    if loc.has("substitutions")? {
        // "%arg" is the substitution's own argument; with an argNum it and the %#@name@ reference become positional
        let mut fmt_key = unit_value(loc, true)?;
        let mut entry = Map::new();
        for (name, sub) in loc.obj()?["substitutions"].obj()? {
            let d = J::Str("d".into());
            let spec = sub.get("formatSpecifier")?.unwrap_or(&d).clone();
            let num = sub.get("argNum")?.filter(|n| n.truthy());
            let pos = num.map_or(String::new(), |n| format!("{}$", n.text()));
            if num.is_some() {
                let Some(J::Str(k)) = &fmt_key else { return crash("object has no attribute 'replace'") };
                fmt_key = Some(J::Str(k.replace(&format!("%#@{name}@"), &format!("%{pos}#@{name}@"))));
            }
            let empty = J::Obj(Map::new());
            let (kind, cases) = rule(sub.get("variations")?.unwrap_or(&empty), true)?;
            if kind == Some("plural") {
                let rep = format!("%{pos}{}", spec.text());
                let cases = cases.into_iter().map(|(c, v)| (c, if let J::Str(s) = &v { J::Str(s.replace("%arg", &rep)) } else { v })).collect();
                entry.insert(name.clone(), plural_dict(cases, spec));
            }
        }
        entry.insert("NSStringLocalizedFormatKey".into(), fmt_key.unwrap_or(J::Null));
        return Ok((Some(J::Obj(entry)), None));
    }
    if loc.has("variations")? {
        let (kind, cases) = rule(&loc.obj()?["variations"], false)?;
        if kind == Some("plural") {
            let (cases, fmt_key, count_name) = positionalize(cases, src_count);
            let sample = cases.get("other").filter(|v| v.truthy()).or_else(|| cases.values().next());
            let fmt = match value_type(sample.and_then(J::as_str).unwrap_or("")) {
                Some(t) => J::Str(t),
                None => fallback.filter(|f| f.truthy()).cloned().unwrap_or(J::Str("d".into())),
            };
            let mut e = Map::new();
            e.insert("NSStringLocalizedFormatKey".into(), J::Str(fmt_key));
            e.insert("value".into(), plural_dict(cases, fmt));
            return Ok((Some(J::Obj(e)), count_name));
        }
        if kind == Some("device") {
            let mut e = Map::new();
            e.insert("NSStringDeviceSpecificRuleType".into(), J::Obj(cases));
            return Ok((Some(J::Obj(e)), None));
        }
    }
    Ok((None, None))
}

type Diags = Vec<(&'static str, String)>;

/// Apple's compile-time checks (probed against Xcode 27): a top-level plural must reference the number and no plural
/// case may nest; substitution plurals are only checked for nesting
fn validate_variations(variations: &J, lang: &str, key: &str, where_: &str, top: bool) -> R<Diags> {
    let mut out = vec![];
    let nested = |n: &J| matches!(n, J::Obj(m) if m.contains_key("variations"));
    if variations.has("plural")? {
        let plural = variations.obj()?["plural"].obj()?;
        for (case, node) in plural {
            if nested(node) {
                out.push(("error", format!("Plural case cannot be further varied ({lang}: {key}|==|{where_}plural.{case})")));
                continue;
            }
            let text = unit_str(node)?.replace("%%", "");
            let specs: Vec<_> = NUMERIC_SPEC.captures_iter(&text).collect();
            if top && specs.len() > 1 {
                out.push((
                    "warning",
                    format!(
                        "Cannot reliably infer argument number for plural variation because %{} is used in multiple positions. Use an explicit substitution instead. ({lang}: {key})",
                        &specs[0][2]
                    ),
                ));
            }
        }
        if top {
            let mut any = false;
            for n in plural.values().filter(|n| !nested(n)) {
                let u = unit_str(n)?;
                if NUMERIC_SPEC.is_match(&u.replace("%%", "")) || NAMED_BARE.is_match(&u) {
                    any = true;
                    break;
                }
            }
            if !any {
                out.push(("error", format!("Plural variation requires referencing the number in the string. To maintain grammatical correctness for strings that do not reference the number of items, use separate top-level strings for one and greater than one. ({lang}: {key})")));
            }
        }
    }
    if let Some(device) = variations.get("device")? {
        for (_, node) in device.obj()? {
            if nested(node) {
                out.extend(validate_variations(&node.obj()?["variations"], lang, key, where_, top)?);
            }
        }
    }
    Ok(out)
}

fn validate_substitutions(loc: &J, lang: &str, key: &str) -> R<Diags> {
    let mut out = vec![];
    let empty = J::Obj(Map::new());
    for (name, sub) in get_or_empty(loc, "substitutions", &empty)?.obj()? {
        let kind = sub.get("variations")?.unwrap_or(&empty);
        if kind.truthy() && !kind.has("plural")? {
            out.push(("error", format!("Cannot reference substitution '{name}' from here because it is not a plain string or plural variation ({lang}: {key})")));
        } else if kind.has("plural")? {
            out.extend(validate_variations(kind, lang, key, &format!("substitutions.{name}."), false)?);
        }
    }
    Ok(out)
}

/// {language: (strings, stringsdict)}
fn compile_tables(catalog: &J, languages: &[String], diags: &mut Diags) -> R<Vec<(String, Map, Map)>> {
    let Some(source) = catalog.obj()?.get("sourceLanguage") else { return crash("KeyError: 'sourceLanguage'") };
    let Some(source) = source.as_str() else { return crash("unhashable or non-string sourceLanguage") };
    let empty = J::Obj(Map::new());
    let strings = catalog.get("strings")?.unwrap_or(&empty).obj()?;
    let mut found = vec![source.to_string()];
    for e in strings.values() {
        for k in get_or_empty(e, "localizations", &empty)?.obj()?.keys() {
            if !found.contains(k) {
                found.push(k.clone());
            }
        }
    }
    if !languages.is_empty() {
        found.retain(|l| languages.contains(l));
    }
    found.sort();
    // a language whose plural cases lost the format specifier still gets the source's NSStringFormatValueTypeKey
    let (mut src_types, mut src_counts): (IndexMap<&str, J>, IndexMap<&str, Option<String>>) = Default::default();
    for (key, e) in strings {
        let src_loc = get_or_empty(e, "localizations", &empty)?.get(source)?;
        if let Some(src_loc) = src_loc.filter(|l| l.truthy()) {
            if src_loc.has("variations")? || src_loc.has("substitutions")? {
                if let Ok((Some(J::Obj(entry)), count)) = entry_for(src_loc, None, None) {
                    if let Some(v) = entry.get("value") {
                        src_types.insert(key, v.get("NSStringFormatValueTypeKey").ok().flatten().cloned().unwrap_or(J::Null));
                        src_counts.insert(key, count);
                    }
                }
            }
        }
    }
    let mut out = vec![];
    for lang in found {
        let (mut st, mut sd) = (Map::new(), Map::new());
        for (key, e) in strings {
            let locs = get_or_empty(e, "localizations", &empty)?;
            let Some(loc) = locs.get(&lang)? else {
                // Apple writes the key as its own value for manually managed keys: in the source language when it has no
                // localization, and in other languages when the source localization is itself a format
                let src = locs.get(source)?;
                let src_is_format = match src {
                    None => false,
                    Some(s) => {
                        s.has("variations")?
                            || s.has("substitutions")?
                            || FORMAT_SPEC
                                .is_match(get_or_empty(s, "stringUnit", &empty)?.get("value")?.filter(|v| v.truthy()).map_or(Ok(""), |v| v.as_str().map_or_else(|| crash("expected string"), Ok))?)
                    }
                };
                if e.get("extractionState")? == Some(&J::Str("manual".into())) && ((lang == source && src.is_none()) || (lang != source && src_is_format)) {
                    st.insert(key.clone(), J::Str(key.clone()));
                }
                continue;
            };
            let mut probs = vec![];
            if loc.has("variations")? {
                probs.extend(validate_variations(&loc.obj()?["variations"], &lang, key, "", lang == source)?);
            }
            if loc.has("substitutions")? {
                probs.extend(validate_substitutions(loc, &lang, key)?);
            }
            let err = probs.iter().any(|(k, _)| *k == "error");
            diags.extend(probs);
            if err {
                continue;
            }
            if lang == source && !loc.has("variations")? && !loc.has("substitutions")? && get_or_empty(loc, "stringUnit", &empty)?.get("state")? == Some(&J::Str("new".into())) {
                continue; // a fresh source-language string has no output: the key is its own value
            }
            let mut loc = loc.clone();
            let device = loc.get("variations")?.unwrap_or(&empty).get("device")?.unwrap_or(&empty).clone();
            if device.has("other")? {
                // the device "other" case is the plain-string fallback, outside the device rule
                let other = &device.obj()?["other"];
                if other.has("variations")? {
                    diags.push(("error", format!("Fallback value cannot be further varied ({lang}: {key}|==|device.other)")));
                    continue;
                }
                st.insert(key.clone(), unit_value(other, true)?.unwrap_or(J::Null));
                let rest: Map = device.obj()?.iter().filter(|(d, _)| *d != "other").map(|(d, v)| (d.clone(), v.clone())).collect();
                let mut l = loc.obj()?.clone();
                l.insert("variations".into(), J::Obj(Map::from([("device".to_string(), J::Obj(rest))])));
                loc = J::Obj(l);
            }
            let (entry, _) = entry_for(&loc, src_types.get(key.as_str()), src_counts.get(key.as_str()).cloned().flatten())?;
            if let Some(entry) = entry {
                sd.insert(key.clone(), entry);
            } else if let Some(v) = unit_value(&loc, true)? {
                st.insert(key.clone(), v);
            }
        }
        out.push((lang, st, sd));
    }
    Ok(out)
}

#[derive(Parser)]
#[command(name = "xcstringstool", infer_long_args = true)]
enum Cli {
    #[command(infer_long_args = true)]
    Compile {
        input: String,
        #[arg(short = 'o', long)]
        output_directory: String,
        #[arg(short = 'f', long, default_value = "stringsAndStringsdict", value_parser = ["stringsAndStringsdict", "stringsdictOnly"])]
        format: String,
        #[arg(short = 'l', long)]
        language: Vec<String>,
        #[arg(long, default_value = "text", value_parser = ["text", "binary"])]
        serialization_format: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        force_build_all_strings: bool,
    },
    #[command(infer_long_args = true)]
    GenerateSymbols {
        input: String,
        #[arg(short = 'o', long)]
        output_directory: String,
        #[arg(short = 'l', long, required = true)]
        language: Vec<String>,
    },
}

/// pathlib's resolve(): absolute, symbolic links resolved as far as the path exists
fn resolve(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut base = abs;
    let mut rest = vec![];
    while !base.exists() {
        match (base.file_name().map(|n| n.to_os_string()), base.parent()) {
            (Some(n), Some(par)) => {
                rest.push(n);
                base = par.to_path_buf();
            }
            _ => break,
        }
    }
    let mut out = std::fs::canonicalize(&base).unwrap_or(base);
    if cfg!(windows) {
        if let Some(s) = out.to_str() {
            if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                out = PathBuf::from(format!(r"\\{unc}"));
            } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
                out = PathBuf::from(stripped);
            }
        }
    }
    for n in rest.into_iter().rev() {
        if n == ".." {
            out.pop();
        } else {
            out.push(n);
        }
    }
    out
}

fn stem(p: &str) -> String {
    let name = Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match name.rfind('.') {
        Some(i) if i > 0 && !name[..i].chars().all(|c| c == '.') => name[..i].to_string(),
        _ => name,
    }
}

fn read_json(path: &str) -> R<J> {
    let text = std::fs::read_to_string(path).map_err(|e| Crash(format!("{path}: {e}")))?;
    serde_json::from_str(&text).map_err(|e| Crash(format!("{path}: {e}")))
}

fn compile(input: &str, outdir: &str, format: &str, languages: &[String], binary: bool, dry_run: bool) -> R<i32> {
    let catalog = read_json(input)?;
    let table = stem(input);
    let mut diags = vec![];
    let mut planned = vec![];
    for (lang, st, sd) in compile_tables(&catalog, languages, &mut diags)? {
        let (st, sd) = if format == "stringsdictOnly" {
            let mut all = st;
            for (k, v) in sd {
                all.insert(k, v);
            }
            (Map::new(), all)
        } else {
            (st, sd)
        };
        for (ext, data) in [("strings", st), ("stringsdict", sd)] {
            if !data.is_empty() {
                planned.push((Path::new(outdir).join(format!("{lang}.lproj")).join(format!("{table}.{ext}")), data));
            }
        }
    }
    for (kind, msg) in &diags {
        eprintln!("{input}: {kind}: {msg}");
    }
    let failed = i32::from(diags.iter().any(|(k, _)| *k == "error"));
    if dry_run {
        for (p, _) in &planned {
            println!("{}", resolve(p).display());
        }
        return Ok(failed);
    }
    for (p, data) in planned {
        std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| Crash(format!("{}: {e}", p.display())))?;
        let v = J::Obj(data).plist()?;
        let bytes = if binary { super::pyplist::binary(&v) } else { super::pyplist::xml(&v).map_or_else(|| crash("strings can't contain control characters; use bytes instead"), Ok)? };
        write_if_changed(&p, &bytes)?;
    }
    Ok(failed)
}

// ---------------------------------------------------------------- generate-symbols

const HEADER: &str = "// \n// GeneratedStringSymbols_{stem}.swift\n// Auto-Generated symbols for localized strings defined in \u{201c}{name}\u{201d}.\n// \n\nimport Foundation\n\n#if SWIFT_PACKAGE\nprivate nonisolated let resourceBundle = Foundation.Bundle.module\n@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)\nprivate nonisolated let resourceBundleDescription = LocalizedStringResource.BundleDescription.atURL(resourceBundle.bundleURL)\n#else\n\nprivate class ResourceBundleClass {}\n@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)\nprivate nonisolated let resourceBundleDescription = LocalizedStringResource.BundleDescription.forClass(ResourceBundleClass.self)\n#endif\n";

/// Swift reserved words: a symbol that is one is escaped with backticks, so the generated file compiles
const SWIFT_KEYWORDS: &str = "associatedtype borrowing class consuming deinit enum extension fileprivate func import init inout internal let nonisolated open operator private precedencegroup protocol public rethrows static struct subscript typealias var break case catch continue default defer do else fallthrough for guard if in repeat return throw switch where while Any as await false is nil self Self super throws true try";

/// The Swift parameter type for one format specifier, as Xcode 27 picks it
fn swift_type(length: Option<&str>, conv: &str) -> &'static str {
    if "dDi".contains(conv) {
        return match length {
            Some("hh") => "Int8",
            Some("h") => "Int16",
            None => "Int32",
            _ => "Int",
        };
    }
    if "uUxXoO".contains(conv) {
        return match length {
            Some("hh") => "UInt8",
            Some("h") => "UInt16",
            None => "UInt32",
            _ => "UInt",
        };
    }
    if "feEgGaA".contains(conv) {
        return if length.is_none() { "Float" } else { "Double" };
    }
    match conv {
        "c" => "CChar",
        "C" => "UInt16",
        "s" => "UnsafePointer<CChar>",
        "S" => "UnsafePointer<UInt16>",
        "p" => "UnsafeRawPointer",
        _ => "String",
    }
}

/// `re.findall(r"[^\W_]+", text)`: runs of letters and digits
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

fn upper_first(w: &str) -> String {
    let mut c = w.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

fn camel(words: &[String]) -> String {
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        let cased = w.chars().any(|c| c.is_lowercase() || c.is_uppercase());
        let w = if cased && !w.chars().any(char::is_lowercase) { upper_first(&w.to_lowercase()) } else { w.clone() };
        let mut c = w.chars();
        let f = c.next().unwrap();
        out += &if i == 0 { f.to_lowercase().collect::<String>() } else { f.to_uppercase().collect::<String>() };
        out += c.as_str();
    }
    out
}

fn identifier(key: &str) -> String {
    let text = SYMBOL_SPEC.replace_all(key, " ").replace(['\'', '\u{2019}'], "");
    let name = camel(&words(&text));
    let name = if name.is_empty() { "string".into() } else { name };
    if name.starts_with(|c: char| c.is_numeric()) {
        return format!("_{name}");
    }
    if SWIFT_KEYWORDS.split_whitespace().any(|k| k == name) {
        format!("`{name}`")
    } else {
        name
    }
}

fn swift_literal(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t")
}

fn escape_swift_keyword(name: &str) -> String {
    if SWIFT_KEYWORDS.split_whitespace().any(|k| k == name) {
        format!("`{name}`")
    } else {
        name.to_string()
    }
}

/// (label, variable, Swift type, specifier) in argument-number order: a substitution claims its argNum position, labelled
/// with its camelCased name and typed by its formatSpecifier; the rest come from the key's and the source value's specifiers
fn arguments(key: &str, locs: &J, source: &str) -> R<Vec<Arg>> {
    let empty = J::Obj(Map::new());
    let lmap = locs.obj()?;
    let mut order = vec![source.to_string()];
    let mut others: Vec<String> = lmap.keys().filter(|l| *l != source).cloned().collect();
    others.sort();
    order.extend(others);
    let src_unit = get_or_empty(locs.get(source)?.filter(|v| v.truthy()).unwrap_or(&empty), "stringUnit", &empty)?;
    let value = src_unit.get("value")?.and_then(J::as_str).map(String::from);
    let submap = order
        .iter()
        .find_map(|l| lmap.get(l).filter(|v| matches!(v, J::Obj(m) if m.contains_key("substitutions"))).and_then(|v| if let J::Obj(m) = v { m.get("substitutions").cloned() } else { None }))
        .unwrap_or(empty.clone());
    let mut args: IndexMap<i64, (Option<String>, String, &'static str, String)> = IndexMap::new();
    let spec_of = |m: &Captures| format!("%{}{}{}", &m[2], m.get(3).map_or("", |g| g.as_str()), &m[4]);
    let pos_of = |m: &Captures, next_seq: &mut i64| -> i64 {
        if let Some(p) = m.get(1).and_then(|g| g.as_str().strip_suffix('$')).and_then(|s| s.parse::<i64>().ok()).filter(|&n| n >= 1) {
            p
        } else {
            let p = *next_seq;
            *next_seq += 1;
            p
        }
    };
    let mut seq = 1i64;
    for m in SYMBOL_SPEC.captures_iter(&key.replace("%%", "")) {
        let pos = pos_of(&m, &mut seq);
        args.entry(pos).or_insert_with(|| (None, format!("arg{pos}"), swift_type(m.get(3).map(|g| g.as_str()), &m[4]), spec_of(&m)));
    }
    if let Some(v) = value {
        let mut vseq = 1i64;
        for m in SYMBOL_SPEC.captures_iter(&v.replace("%%", "")) {
            let pos = pos_of(&m, &mut vseq);
            args.entry(pos).or_insert_with(|| (None, format!("arg{pos}"), swift_type(m.get(3).map(|g| g.as_str()), &m[4]), spec_of(&m)));
        }
    }
    for (pos, (name, sub)) in submap.obj()?.iter().enumerate() {
        let n = match sub.get("argNum")? {
            None => pos as i64 + 1,
            Some(J::Int(i)) => *i,
            Some(_) => return crash("unsupported argNum"),
        };
        let w = words(name);
        let label = (!w.is_empty()).then(|| escape_swift_keyword(&camel(&w)));
        let fmt = sub.get("formatSpecifier")?.map_or("d".to_string(), J::text);
        let (length, conv) = LEN_CONV.captures(&fmt).map_or((None, "d".to_string()), |m| (m.get(1).map(|g| g.as_str().to_string()), m[2].to_string()));
        let var = label.clone().unwrap_or(format!("arg{n}"));
        args.insert(n, (label, var, swift_type(length.as_deref(), &conv), format!("%{fmt}")));
    }
    args.sort_keys();
    Ok(args.into_values().collect())
}

fn symbol(key: &str, entry: &J, stem: &str, source: &str) -> R<String> {
    let mut doc = vec![];
    if let Some(c) = entry.get("comment")?.filter(|c| c.truthy()) {
        let Some(c) = c.as_str() else { return crash("object has no attribute 'split'") };
        let safe_c = c.replace("*/", "*\\/");
        let mut lines = safe_c.split('\n');
        doc.push(format!("     {}", lines.next().unwrap()));
        doc.extend(lines.map(String::from));
        doc.push("     ".into());
    }
    let safe_key = key.replace("*/", "*\\/");
    doc.push(format!("     Localized string for key \u{201c}{safe_key}\u{201d} in table \u{201c}{stem}.xcstrings\u{201d}."));
    let mut out = vec!["    /**".to_string()];
    out.extend(doc);
    out.push("     */".into());
    let (name, lit) = (identifier(key), swift_literal(key));
    let empty = J::Obj(Map::new());
    let args = arguments(key, get_or_empty(entry, "localizations", &empty)?, source)?;
    if args.is_empty() {
        out.push(format!("    static var {name}: LocalizedStringResource {{"));
        out.push(format!("        LocalizedStringResource(\"{lit}\", table: \"{stem}\", bundle: resourceBundleDescription)"));
    } else {
        let params = args.iter().map(|(l, v, t, _)| if l.is_some() { format!("{v}: {t}") } else { format!("_ {v}: {t}") }).collect::<Vec<_>>().join(", ");
        let default: String = args.iter().map(|(_, v, t, s)| if *t == "String" { format!("\\({v})") } else { format!("\\({v}, specifier: \"{s}\")") }).collect();
        out.push(format!("    static func {name}({params}) -> LocalizedStringResource {{"));
        out.push(format!("        LocalizedStringResource(\"{lit}\", defaultValue: \"{default}\", table: \"{stem}\", bundle: resourceBundleDescription)"));
    }
    out.push("    }".into());
    Ok(out.join("\n"))
}

fn swift_symbols(catalog: &J, name: &str, stem: &str) -> R<String> {
    let Some(source) = catalog.obj()?.get("sourceLanguage").and_then(J::as_str) else { return crash("KeyError: 'sourceLanguage'") };
    let empty = J::Obj(Map::new());
    let strings = catalog.get("strings")?.unwrap_or(&empty).obj()?;
    let mut keys: Vec<&String> = strings.keys().collect();
    keys.sort();
    let mut manual = vec![];
    for k in keys {
        if strings[k].get("extractionState")? == Some(&J::Str("manual".into())) {
            manual.push((k, &strings[k]));
        }
    }
    // keys that differ only in case or punctuation make the same symbol: every key of such a group goes without one
    let mut names: IndexMap<String, Vec<String>> = IndexMap::new();
    for (k, _) in &manual {
        names.entry(identifier(k)).or_default().push(k.to_string());
    }
    let mut clashes: Vec<(&String, &Vec<String>)> = names.iter().filter(|(_, ks)| ks.len() > 1).collect();
    clashes.sort();
    for (n, ks) in &clashes {
        eprintln!("warning: {stem}.xcstrings: no symbol '{n}' for keys {} (same name)", repr_list(ks));
    }
    manual.retain(|(k, _)| !clashes.iter().any(|(n, _)| **n == identifier(k)));
    if manual.is_empty() {
        return Ok(String::new());
    }
    let body = manual.iter().map(|(k, e)| symbol(k, e, stem, source)).collect::<R<Vec<_>>>()?.join("\n\n");
    let head = HEADER.replace("{stem}", stem).replace("{name}", name) + "\n@available(macOS 13, iOS 16, tvOS 16, watchOS 9, *)\n";
    if stem == "Localizable" {
        // the default table's symbols sit flat in the extension; every other table is namespaced
        return Ok(format!("{head}nonisolated extension LocalizedStringResource {{\n{body}\n}}"));
    }
    let enum_name: String = words(stem).iter().map(|w| upper_first(w)).collect();
    let enum_name = if enum_name.is_empty() { "Strings".into() } else { enum_name };
    let indented = body.split('\n').map(|l| if l.is_empty() { String::new() } else { format!("    {l}") }).collect::<Vec<_>>().join("\n");
    Ok(format!("{head}nonisolated extension LocalizedStringResource {{\n    /// Namespace for strings in file \u{201c}{name}\u{201d}.\n    enum {enum_name} {{\n{indented}\n    }}\n}}"))
}

fn generate_symbols(input: &str, outdir: &str, language: &[String]) -> R<i32> {
    if language != ["swift"] {
        eprintln!("error: only --language swift is supported");
        return Ok(1);
    }
    std::fs::create_dir_all(outdir).map_err(|e| Crash(format!("{outdir}: {e}")))?;
    let name = Path::new(input).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let st = stem(input);
    let text = swift_symbols(&read_json(input)?, &name, &st)?;
    let p = Path::new(outdir).join(format!("GeneratedStringSymbols_{st}.swift"));
    write_if_changed(&p, text.as_bytes())?;
    Ok(0)
}

/// #242: write output only when file contents actually changed so incremental build mtimes stay clean.
fn write_if_changed(p: &Path, data: &[u8]) -> R<()> {
    if std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == data.len() as u64)
        && std::fs::read(p).is_ok_and(|cur| cur == data)
    {
        return Ok(());
    }
    std::fs::write(p, data).map_err(|e| Crash(format!("{}: {e}", p.display())))
}

/// `x86sim tool xcstringstool ARGS`
pub fn run(args: Vec<std::ffi::OsString>) -> anyhow::Result<i32> {
    Ok(main(&args.iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>()))
}

/// xcstringstool's exit status
pub fn main(argv: &[String]) -> i32 {
    let cli = match crate::exit::parse::<Cli>("xcstringstool", argv) {
        Ok(c) => c,
        Err(e) => return crate::exit::report(Err(e)),
    };
    let r = match cli {
        Cli::Compile { input, output_directory, format, language, serialization_format, dry_run, .. } => {
            compile(&input, &output_directory, &format, &language, serialization_format == "binary", dry_run)
        }
        Cli::GenerateSymbols { input, output_directory, language } => generate_symbols(&input, &output_directory, &language),
    };
    r.unwrap_or_else(|Crash(m)| {
        eprintln!("xcstringstool: {m}");
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/dev/fixtures/xcstrings")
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
                if cfg!(windows) && !bytes.starts_with(b"bplist") && !bytes.starts_with(&[0xFF, 0xFE]) && !bytes.starts_with(&[0xFE, 0xFF]) {
                    if let Ok(s) = std::str::from_utf8(&bytes) {
                        bytes = s.replace("\r\n", "\n").into_bytes();
                    }
                }
                out.insert(rel, bytes);
                }
            }
        }
        out
    }

    /// The Python original's tables (XML and binary), diagnostics and Swift symbols for two catalogs with plurals,
    /// named and positional arguments, substitutions, device variations and manual keys
    #[test]
    fn golden_catalogs() {
        let out = std::env::temp_dir().join(format!("x86sim-xcstrings-test-{}", std::process::id()));
        for name in ["Localizable", "Settings"] {
            let _ = std::fs::remove_dir_all(&out);
            let src = fixtures().join(format!("{name}.xcstrings"));
            let golden = fixtures().join(format!("golden-{name}"));
            let s = src.to_str().unwrap();
            let ok = compile(s, out.join("text").to_str().unwrap(), "stringsAndStringsdict", &[], false, false).ok().unwrap();
            assert_eq!(ok, i32::from(name == "Settings"));
            compile(s, out.join("binary").to_str().unwrap(), "stringsAndStringsdict", &[], true, false).ok().unwrap();
            assert_eq!(generate_symbols(s, out.join("symbols").to_str().unwrap(), &["swift".into()]).ok().unwrap(), 0);
            let mut want = tree(&golden);
            want.remove("compile.stderr");
            assert_eq!(tree(&out), want, "{name}");
            let mut diags = vec![];
            compile_tables(&read_json(s).ok().unwrap(), &[], &mut diags).ok().unwrap();
            let text: String = diags.iter().map(|(k, m)| format!("xcstrings/{name}.xcstrings: {k}: {m}\n")).collect();
            assert_eq!(text, std::fs::read_to_string(golden.join("compile.stderr")).unwrap().replace("\r\n", "\n"), "{name}");
        }
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn symbols_names() {
        assert_eq!(identifier("Cancel"), "cancel");
        assert_eq!(identifier("CANCEL"), "cancel");
        assert_eq!(identifier("continue"), "`continue`");
        assert_eq!(identifier("1st place"), "_1stPlace");
        assert_eq!(identifier("%lld items"), "items");
        assert_eq!(identifier("It's ok"), "itsOk");
        assert_eq!(identifier("%%"), "string");
    }

    #[test]
    fn reordered_positional_specifiers_map_types_by_explicit_index() {
        let empty = J::Obj(Map::new());
        let args = arguments("%2$@ sent %1$lld messages (%2$@)", &empty, "en").ok().unwrap();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], (None, "arg1".to_string(), "Int", "%lld".to_string()));
        assert_eq!(args[1], (None, "arg2".to_string(), "String", "%@".to_string()));

        // Swift keyword substitution label, carriage return, and doc-comment `*/` sanitization.
        let catalog: J = serde_json::from_str(
            r#"{
                "sourceLanguage": "en",
                "strings": {
                    "line1\r\n%2$@ %1$lld": {
                        "extractionState": "manual",
                        "comment": "end */ comment",
                        "localizations": {
                            "en": {
                                "stringUnit": { "state": "translated", "value": "line1\r\n%2$@ %1$lld" }
                            }
                        }
                    },
                    "count %#@default@": {
                        "extractionState": "manual",
                        "localizations": {
                            "en": {
                                "stringUnit": { "state": "translated", "value": "count %#@default@" },
                                "substitutions": {
                                    "default": { "argNum": 1, "formatSpecifier": "lld" }
                                }
                            }
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let swift = swift_symbols(&catalog, "Localizable.xcstrings", "Localizable").ok().unwrap();
        assert!(swift.contains("(_ arg1: Int, _ arg2: String)"), "{swift}");
        assert!(swift.contains("\\r\\n"), "{swift}");
        assert!(!swift.contains("end */ comment"), "{swift}");
        assert!(swift.contains("(`default`: Int)"), "{swift}");
    }
}
