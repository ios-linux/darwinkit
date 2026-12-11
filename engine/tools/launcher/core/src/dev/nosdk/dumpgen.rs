//! dumpgen: the device-side layout of SwiftUI / SwiftUICore types, read from reflection dumps of the iPhone's shared
//! cache (`ipsw swift-dump CACHE IMAGE --demangle --no-color`, cached in --scratch, never committed): each type's
//! declaration blocks (stored fields, nested types), the extensions that name it, and how many exported symbols mention
//! it (a proxy for frozen-like: the device exports code for the exact type). Sizes: probe them with
//! tools/dev/nosdk/swiftui/layout-probe.swift (docs/NO-XCODE.md).
use anyhow::{bail, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(clap::Args, Debug)]
pub struct Args {
    /// type names, e.g. Color Font
    #[arg(required = true)]
    names: Vec<String>,
    /// the dyld shared cache
    #[arg(long)]
    cache: PathBuf,
    /// where the dumps are cached (keep it out of the repo)
    #[arg(long)]
    scratch: PathBuf,
    /// a file of demangled exported symbols, one per line
    #[arg(long)]
    demangled: Option<PathBuf>,
    #[arg(long)]
    refresh: bool,
}

const IMAGES: [&str; 2] = ["SwiftUI", "SwiftUICore"];

fn dump(a: &Args, image: &str) -> Result<Vec<String>> {
    let path = a.scratch.join(format!("{image}.txt"));
    if a.refresh || !path.exists() {
        std::fs::create_dir_all(&a.scratch)?;
        eprintln!("== ipsw swift-dump {image} (cached at {})", path.display());
        let img = format!("/System/Library/Frameworks/{image}.framework/{image}");
        let o = Command::new("ipsw").arg("swift-dump").arg(&a.cache).arg(img).args(["--demangle", "--no-color"]).stderr(Stdio::inherit()).output()?;
        if !o.status.success() {
            bail!("ipsw failed for {image}");
        }
        std::fs::write(&path, &o.stdout)?;
    }
    Ok(std::fs::read_to_string(&path)?.lines().map(String::from).collect())
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// NAME at i in s, not followed by a word character or $
fn ends_name(s: &str, i: usize, name: &str) -> bool {
    !s[i + name.len()..].starts_with(word)
}

/// "struct|enum|class|protocol [Outer. or Module:]NAME[.Nested] {": the declaration's "kind token"
fn decl(line: &str, name: &str) -> Option<String> {
    let (kind, rest) = line.split_once(' ')?;
    if !["struct", "enum", "class", "protocol"].contains(&kind) {
        return None;
    }
    let token = rest.split(' ').next()?;
    if !rest[token.len()..].starts_with(" {") {
        return None;
    }
    let ok = token.match_indices(name).any(|(i, _)| {
        let (pre, suf) = (&token[..i], &token[i + name.len()..]);
        let pre_ok = pre.is_empty() || (pre.ends_with(['.', ':']) && pre[..pre.len() - 1].chars().all(|c| word(c) || c == '.'));
        let suf_ok = suf.is_empty() || suf.strip_prefix('.').is_some_and(|s| !s.is_empty() && s.chars().all(word));
        pre_ok && suf_ok
    });
    ok.then(|| format!("{kind} {token}"))
}

/// The declaration block of every type whose last name component is NAME, plus its nested types
pub fn blocks_for(lines: &[String], name: &str) -> Vec<(String, Vec<String>)> {
    let (mut hits, mut i) = (vec![], 0);
    while i < lines.len() {
        let Some(full) = decl(&lines[i], name) else {
            i += 1;
            continue;
        };
        let start = i;
        while i < lines.len() && lines[i] != "}" && !lines[i].ends_with("{}") {
            i += 1;
        }
        if i < lines.len() && lines[i].ends_with("{}") {
            hits.push((full, vec![lines[i].clone()]));
        } else {
            hits.push((full, lines[start..(i + 1).min(lines.len())].to_vec()));
        }
        i += 1;
    }
    hits
}

/// "extension ..." lines naming the type (after a . or :)
pub fn conformances(lines: &[String], name: &str) -> Vec<String> {
    lines.iter().filter(|l| l.starts_with("extension ") && l.match_indices(name).any(|(i, _)| i > 0 && l[..i].ends_with(['.', ':']) && ends_name(l, i, name))).cloned().collect()
}

/// How many demangled symbols mention ".NAME", and the first 25
pub fn symbol_hits(demangled: &[String], name: &str) -> (usize, Vec<String>) {
    let hits: Vec<&String> = demangled.iter().filter(|l| l.match_indices(name).any(|(i, _)| i > 0 && l[..i].ends_with('.') && ends_name(l, i, name))).collect();
    (hits.len(), hits.iter().take(25).map(|s| s.to_string()).collect())
}

pub fn run(a: &Args) -> Result<i32> {
    let mut lines = vec![];
    for image in IMAGES {
        lines.extend(dump(a, image)?);
    }
    let dem: Vec<String> = match &a.demangled {
        Some(p) => std::fs::read_to_string(p)?.lines().map(String::from).collect(),
        None => vec![],
    };
    for name in &a.names {
        let blocks = blocks_for(&lines, name);
        if blocks.is_empty() {
            println!("== {name}: NOT FOUND in {} dumps", IMAGES.join("/"));
            continue;
        }
        println!("== {name}: {} declaration(s)", blocks.len());
        for (full, body) in &blocks {
            println!("--- {full}\n{}", body.join("\n"));
        }
        let cons = conformances(&lines, name);
        if !cons.is_empty() {
            println!("--- conformances mentioning {name}: {}\n{}", cons.len(), cons[..cons.len().min(15)].join("\n"));
        }
        let (n, sample) = symbol_hits(&dem, name);
        println!("--- exported symbol mentions: {n} -> {}", if n > 0 { "frozen-like (device exports symbols)" } else { "no exported methods (inline-only or resilient)" });
        for s in sample {
            println!("    {s}");
        }
    }
    Ok(0)
}
