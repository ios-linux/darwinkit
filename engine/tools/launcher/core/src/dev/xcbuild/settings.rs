//! Build settings as Xcode resolves them: levels (defaults, the project's xcconfig and settings, the target's, the
//! command line), lowest first; `$(inherited)` is the value one level down; `$(VAR)`, `${VAR}` and `$VAR` expand,
//! with modifiers (`$(PRODUCT_NAME:c99extidentifier)`, `:default=...`); `KEY[sdk=iphonesimulator*][config=Debug]`
//! applies where its conditions match.
use super::path;
use regex_lite::Regex;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

pub type Layer = HashMap<String, String>;

/// What conditions test: sdk (with its version), arch, config, variant
pub type Ctx = [(&'static str, String)];

static VAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\(([^()]*(?:\([^()]*\)[^()]*)*)\)|\$\{([^{}]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)").unwrap());
static COND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[(\w+)=([^\]]*)\]").unwrap());

/// fnmatch: `*`, `?`, `[set]`, `[!set]` (ranges a-z), the rest literal
pub fn fnmatch(name: &str, pat: &str) -> bool {
    let (n, p): (Vec<char>, Vec<char>) = (name.chars().collect(), pat.chars().collect());
    fn go(n: &[char], p: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|i| go(&n[i..], &p[1..])),
            Some('?') => !n.is_empty() && go(&n[1..], &p[1..]),
            Some('[') => {
                // the set runs to the next "]" (a "]" first in it is a member); none: a literal "["
                let start = 1 + (p.get(1) == Some(&'!')) as usize;
                let Some(end) = p.iter().skip(start + 1).position(|&c| c == ']').map(|e| e + start + 1) else {
                    return n.first() == Some(&'[') && go(&n[1..], &p[1..]);
                };
                let Some(&c) = n.first() else { return false };
                let set = &p[start..end];
                let mut hit = false;
                let mut i = 0;
                while i < set.len() {
                    if i + 2 < set.len() && set[i + 1] == '-' {
                        hit |= (set[i]..=set[i + 2]).contains(&c);
                        i += 3;
                    } else {
                        hit |= set[i] == c;
                        i += 1;
                    }
                }
                hit != (start == 2) && go(&n[1..], &p[end + 1..])
            }
            Some(&c) => n.first() == Some(&c) && go(&n[1..], &p[1..]),
        }
    }
    go(&n, &p)
}

/// `[sdk=iphonesimulator*][arch=arm64]` against the build: every condition must match
pub fn cond_match(cond: &str, ctx: &Ctx) -> bool {
    COND.captures_iter(cond).all(|c| ctx.iter().find(|(k, _)| *k == &c[1]).is_some_and(|(_, have)| fnmatch(have, &c[2])))
}

/// A settings dictionary (the project's or a target's) as a level: conditional keys that match win over the plain one
pub fn layer(d: &plist::Dictionary, ctx: &Ctx) -> Layer {
    let mut out = Layer::new();
    let mut cond = vec![];
    for (k, v) in d {
        let v = match v {
            plist::Value::String(s) => s.clone(),
            plist::Value::Array(a) => a.iter().map(|x| x.as_string().unwrap_or_default()).collect::<Vec<_>>().join(" "),
            v => format!("{v:?}"),
        };
        match k.split_once('[') {
            Some((base, c)) => {
                if cond_match(&format!("[{c}"), ctx) {
                    cond.push((base.trim().to_string(), v));
                }
            }
            None => {
                out.insert(k.trim().to_string(), v);
            }
        }
    }
    out.extend(cond);
    out
}

pub fn c99ext(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{s}")
    } else {
        s
    }
}

/// `$(VAR:modifier)`; None for a modifier Xcode has and this does not
pub fn modifier(m: &str, v: &str) -> Option<String> {
    Some(match m {
        "c99extidentifier" | "identifier" => c99ext(v),
        "rfc1034identifier" => v.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '-' }).collect(),
        "lower" => v.to_lowercase(),
        "upper" => v.to_uppercase(),
        "quote" => path::quote(v),
        "dir" => Some(path::dirname(v)).filter(|d| !d.is_empty()).unwrap_or(".").to_string(),
        "file" => path::basename(v).to_string(),
        "base" => path::splitext(path::basename(v)).0.to_string(),
        "suffix" => path::splitext(v).1.to_string(),
        "standardizepath" => path::normpath(v),
        "absolutepath" => path::abspath(v),
        _ => return None,
    })
}

/// A target's settings
#[derive(Default)]
pub struct Settings {
    layers: Vec<Layer>,
    cache: RefCell<HashMap<(String, Option<usize>), String>>,
}

impl Settings {
    pub fn new(layers: Vec<Layer>) -> Self {
        Settings { layers, cache: Default::default() }
    }

    /// The value of KEY at the highest level below `below` (all levels: None), and that level
    fn raw(&self, key: &str, below: Option<usize>) -> Option<(&str, usize)> {
        (0..below.unwrap_or(self.layers.len())).rev().find_map(|i| self.layers[i].get(key).map(|v| (v.as_str(), i)))
    }

    pub fn get(&self, key: &str) -> String {
        self.get_at(key, None, &[])
    }

    /// (`stack`: the keys being expanded, a cycle gives "")
    fn get_at(&self, key: &str, below: Option<usize>, stack: &[String]) -> String {
        let ck = (key.to_string(), below);
        if let Some(v) = self.cache.borrow().get(&ck) {
            return v.clone();
        }
        if stack.iter().any(|k| k == key) {
            return String::new();
        }
        let r = match self.raw(key, below) {
            None if matches!(key, "HOME" | "USER" | "PATH" | "TMPDIR") => std::env::var(key).unwrap_or_default(),
            None => String::new(),
            Some((v, lvl)) => {
                let st: Vec<String> = stack.iter().cloned().chain([key.to_string()]).collect();
                self.expand_at(v, Some((key, lvl)), &st)
            }
        };
        self.cache.borrow_mut().insert(ck, r.clone());
        r
    }

    pub fn expand(&self, v: &str) -> String {
        self.expand_at(v, None, &[])
    }

    /// `at`: the key and level the value is from (for $(inherited))
    fn expand_at(&self, value: &str, at: Option<(&str, usize)>, stack: &[String]) -> String {
        let sub = |c: &regex_lite::Captures| -> String {
            let expr = c.get(1).or(c.get(2)).or(c.get(3)).map_or("", |m| m.as_str());
            let mut parts = expr.split(':');
            let first = parts.next().unwrap_or("");
            let name = if first.contains('$') { self.expand_at(first, at, stack) } else { first.to_string() };
            let mut val = if name == "inherited" {
                match at {
                    Some((key, lvl)) => self.get_at(key, Some(lvl), &stack[..stack.len().saturating_sub(1)]),
                    None => String::new(),
                }
            } else {
                self.get_at(&name, None, stack)
            };
            for m in parts {
                if let Some(d) = m.strip_prefix("default=") {
                    if val.is_empty() {
                        val = self.expand_at(d, at, stack);
                    }
                } else if let Some(v) = modifier(m, &val) {
                    val = v;
                }
            }
            val
        };
        let mut value = value.to_string();
        for _ in 0..8 {
            let new = VAR.replace_all(&value, &sub).into_owned();
            if new == value {
                break;
            }
            value = new;
        }
        value
    }

    /// A list setting as words
    pub fn list(&self, key: &str) -> Vec<String> {
        let v = self.get(key);
        let v = v.trim();
        if v.is_empty() {
            return vec![];
        }
        path::split(v).unwrap_or_else(|| v.split_whitespace().map(String::from).collect())
    }

    pub fn yes(&self, key: &str, default: bool) -> bool {
        let v = self.get(key).trim().to_uppercase();
        if v.is_empty() {
            default
        } else {
            matches!(v.as_str(), "YES" | "TRUE" | "1")
        }
    }

    pub fn keys(&self) -> BTreeSet<String> {
        self.layers.iter().flat_map(|l| l.keys().cloned()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layers(v: &[&[(&str, &str)]]) -> Settings {
        Settings::new(v.iter().map(|l| l.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()).collect())
    }

    #[test]
    fn expansion() {
        let s = layers(&[
            &[("PRODUCT_NAME", "$(TARGET_NAME)"), ("TARGET_NAME", "my-app 2"), ("FLAGS", "-a"), ("A", "$(B)"), ("B", "$(A)")],
            &[("FLAGS", "$(inherited) -b"), ("MOD", "$(PRODUCT_NAME:c99extidentifier)"), ("R", "$(PRODUCT_NAME:rfc1034identifier:lower)")],
            &[("FLAGS", "$(inherited) -c ${PRODUCT_NAME} $TARGET_NAME"), ("D", "$(NOPE:default=x$(TARGET_NAME))"), ("E", "$(NOPE:default=$(TARGET_NAME:upper))"), ("N", "$(X_$(TARGET_NAME))")],
        ]);
        assert_eq!(s.get("FLAGS"), "-a -b -c my-app 2 my-app 2");
        assert_eq!(s.get("MOD"), "my_app_2");
        assert_eq!(s.get("R"), "my-app-2");
        assert_eq!(s.get("D"), "xmy-app 2");
        // (a ":" inside a default value cuts it, as the old builder did)
        assert_eq!(s.get("E"), "$(TARGET_NAME");
        assert_eq!(s.get("A"), "");
        assert_eq!(s.get("N"), "");
        assert_eq!(s.expand("$(inherited) $(FLAGS)"), " -a -b -c my-app 2 my-app 2");
        assert!(s.yes("NONE", true) && !s.yes("FLAGS", true));
        assert_eq!(c99ext("1a.b"), "_1a_b");
    }

    #[test]
    fn conditions() {
        let ctx = [("sdk", "iphonesimulator27.2".to_string()), ("arch", "arm64".to_string()), ("config", "Debug".to_string())];
        assert!(cond_match("[sdk=iphonesimulator*][arch=arm64]", &ctx));
        assert!(!cond_match("[sdk=iphoneos*]", &ctx));
        assert!(!cond_match("[variant=normal]", &ctx));
        assert!(cond_match("[arch=arm6?]", &ctx) && cond_match("[arch=*64]", &ctx) && !cond_match("[arch=x86*]", &ctx));
        assert!(fnmatch("arm64", "arm6[0-9]") && !fnmatch("arm64", "arm6[!4]") && fnmatch("]", "[]]"));
        assert!(fnmatch("a[b", "a[b") && fnmatch("x?z", "x?z") && fnmatch("", "*"));
        let mut d = plist::Dictionary::new();
        d.insert("OTHER[sdk=iphonesimulator*]".into(), "sim".into());
        d.insert("OTHER".into(), "any".into());
        d.insert("LIST".into(), plist::Value::Array(vec!["a".into(), "b".into()]));
        let l = layer(&d, &ctx);
        assert_eq!((l["OTHER"].as_str(), l["LIST"].as_str()), ("sim", "a b"));
    }
}
