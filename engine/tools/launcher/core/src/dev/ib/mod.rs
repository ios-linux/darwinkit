//! ibtool for Swift Build, xtool and the CocoaPods builder: the `--version` probe, xib and storyboard compiles into
//! NIBArchive nibs byte-identical to Apple's ibtool 27.0 (tests/dev/fixtures/ibtool/golden), and `--link`.
//!
//! Only documents whose output is known to match Apple's compile; anything else is refused with an `error:` line (or,
//! when Swift Build is installed, handed to sweetpad's ibtool with a `warning:` line: its nibs load in UIKit but are
//! not Apple's bytes). The object-graph rules come from the golden corpus: objects in first-reference order, per-class
//! value order, geometry as 0x07-tagged little-endian doubles, the class table in first-use order with the NSColor /
//! NSFont superclass entries; the key table is an __NSSetM's order (keyorder.rs). macOS (MacOSX.Cocoa) xibs: mac/.
mod keyorder;
mod mac;
pub mod nib;
mod storyboard;
pub(crate) mod xib;

use super::py::{repr_opt, repr_str};
use super::xmltree::El;
use nib::{Obj, Val};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const VERSION_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>com.apple.ibtool.version</key><dict>\n<key>bundle-version</key><string>25098</string>\n<key>short-bundle-version</key><string>27.0</string>\n</dict></dict></plist>\n";

/// Why a compile stopped: a document this compiler refuses (sweetpad may take it), or input the original crashed on
/// (no fallback, exit 1)
#[derive(Debug)]
pub enum Fail {
    Refuse(String),
    Crash(String),
}

pub type R<T> = Result<T, Fail>;

macro_rules! refuse {
    ($($t:tt)*) => { return Err($crate::dev::ib::Fail::Refuse(format!($($t)*))) };
}
pub(crate) use refuse;

fn crash<T>(msg: impl Into<String>) -> R<T> {
    Err(Fail::Crash(msg.into()))
}

/// The command line's settings every builder sees
#[derive(Clone, Default)]
pub struct Ctx {
    /// --module: the module of customModuleProvider="target" classes
    pub module: Option<String>,
    /// --minimum-deployment-target; none reads as 17.0 or later
    pub min_deploy: Option<(u64, u64)>,
    /// storyboard compiles into an .lproj wrap user strings in NSLocalizableString
    pub localize: bool,
    /// the first navigation scene's bar centre, for static-table footers
    pub nav_bar_center_y: Option<f64>,
}

/// A Python value in one slot of the original's event tuples, which mixed two orders: (selector, destination id,
/// event type, source) from controls and (selector, source, destination, event type) once a cell remapped them.
/// Kept as the original had them, so the same inputs fail the same way.
#[derive(Clone, Debug)]
pub enum P {
    S(Option<String>),
    O(usize),
}

impl P {
    fn repr(&self) -> String {
        match self {
            P::S(s) => repr_opt(s.as_deref()),
            P::O(_) => "<__main__.Obj object at 0x0>".into(),
        }
    }

    fn obj(&self) -> R<usize> {
        match self {
            P::O(o) => Ok(*o),
            P::S(_) => crash("'str' object has no attribute 'idx'"),
        }
    }

    fn s(v: Option<&str>) -> P {
        P::S(v.map(String::from))
    }
}

pub type Ev = [P; 4];

/// A runtime-attribute pair deferred until after the connections (Apple encodes them there)
#[derive(Clone)]
pub enum Kv<'a> {
    /// a switch's frame, as an NSValue rect
    Rect(usize, String),
    /// an element's userDefinedRuntimeAttributes on a target
    Uda(&'a El, usize),
}

/// The object graph of one nib under construction, with the pools Apple shares objects through
#[derive(Default)]
pub struct B<'a> {
    pub ctx: Ctx,
    pub objs: Vec<Obj>,
    strings: HashMap<String, usize>,
    colors: HashMap<String, usize>,
    fonts: HashMap<String, usize>,
    images: HashMap<String, usize>,
    state_nums: HashMap<i64, usize>,
    pub kv_pairs: Vec<Kv<'a>>,
    /// prototype archives: NSShouldBeArchived between NSConstantV2 and NSConstant, int64 relations
    pub cell_const: bool,
    /// scene nibs: deferred (element, target) runtime-attribute pairs and the shared empty array
    pub pairs: Vec<(Option<&'a El>, usize)>,
    empty: Option<usize>,
}

impl B<'_> {
    pub fn new(ctx: &Ctx) -> Self {
        B { ctx: ctx.clone(), ..Default::default() }
    }

    pub fn new_obj(&mut self, cls: &'static str) -> usize {
        self.objs.push(Obj { cls, values: vec![] });
        self.objs.len() - 1
    }

    pub fn add(&mut self, o: usize, key: &str, v: Val) {
        self.objs[o].values.push((key.into(), v));
    }

    pub fn insert(&mut self, o: usize, at: usize, key: &str, v: Val) {
        self.objs[o].values.insert(at, (key.into(), v));
    }

    pub fn set(&mut self, o: usize, key: &str, v: Val) {
        for slot in self.objs[o].values.iter_mut().filter(|(k, _)| k == key) {
            slot.1 = v.clone();
        }
    }

    pub fn nvals(&self, o: usize) -> usize {
        self.objs[o].values.len()
    }

    pub fn cls(&self, o: usize) -> &'static str {
        self.objs[o].cls
    }

    pub fn add_ref(&mut self, o: usize, key: &str, target: usize) {
        self.add(o, key, Val::Ref(target));
    }

    pub fn add_nil(&mut self, o: usize, key: &str) {
        self.add(o, key, Val::Nil);
    }

    pub fn add_bool(&mut self, o: usize, key: &str, v: bool) {
        self.add(o, key, if v { Val::True } else { Val::False });
    }

    pub fn add_i8(&mut self, o: usize, key: &str, v: i64) {
        self.add(o, key, Val::I8(v));
    }

    pub fn add_f32(&mut self, o: usize, key: &str, v: f64) {
        self.add(o, key, Val::F32(v as f32));
    }

    pub fn add_f64(&mut self, o: usize, key: &str, v: f64) {
        self.add(o, key, Val::F64(v));
    }

    pub fn add_geom(&mut self, o: usize, key: &str, nums: &[f64]) {
        self.add(o, key, geom(nums));
    }

    /// An int8 when it fits, else int16 / int32 / int64 (golden event masks: 64 -> int8, 4096 -> int16)
    pub fn add_int_fit(&mut self, o: usize, key: &str, v: i64) {
        let val = if i8::try_from(v).is_ok() {
            Val::I8(v)
        } else if i16::try_from(v).is_ok() {
            Val::I16(v)
        } else if i32::try_from(v).is_ok() {
            Val::I32(v)
        } else {
            Val::I64(v)
        };
        self.add(o, key, val);
    }

    /// The pooled NSString for a text
    pub fn string(&mut self, text: &str) -> usize {
        if let Some(&o) = self.strings.get(text) {
            return o;
        }
        let o = self.new_obj("NSString");
        self.add(o, "NS.bytes", Val::Data(text.as_bytes().to_vec()));
        self.strings.insert(text.into(), o);
        o
    }

    /// A key whose value is a pooled string
    pub fn add_str(&mut self, o: usize, key: &str, text: &str) {
        let s = self.string(text);
        self.add_ref(o, key, s);
    }

    /// An array (NSArray / NSMutableArray / dictionaries) shell with its items
    pub fn array(&mut self, cls: &'static str, items: &[usize]) -> usize {
        let a = self.new_obj(cls);
        self.fill(a, items);
        a
    }

    pub fn fill(&mut self, a: usize, items: &[usize]) {
        self.add_bool(a, "NSInlinedValue", false);
        for &i in items {
            self.add_ref(a, "UINibEncoderEmptyKey", i);
        }
    }

    pub fn push(&mut self, a: usize, item: usize) {
        self.add_ref(a, "UINibEncoderEmptyKey", item);
    }

    /// The scene's one shared empty NSArray, made on first use
    pub fn empty_array(&mut self) -> usize {
        if let Some(e) = self.empty {
            return e;
        }
        let e = self.array("NSArray", &[]);
        self.empty = Some(e);
        e
    }

    /// A UIImageNibPlaceholder: an SF Symbol (catalog="system") is 0 x 0, a catalog image 1 x 1
    pub fn image_nib(&mut self, name: &str, symbol: bool) -> usize {
        let o = self.new_obj("UIImageNibPlaceholder");
        let side = if symbol { 0.0 } else { 1.0 };
        self.add_f32(o, "UIImageWidth", side);
        self.add_f32(o, "UIImageHeight", side);
        self.add_str(o, "UIResourceName", name);
        if symbol {
            self.add_str(o, "UISystemSymbolResourceName", name);
        } else {
            self.add_nil(o, "UISystemSymbolResourceName");
        }
        self.add_nil(o, "UISymbolImageConfiguration");
        self.add_nil(o, "UIResourceCatalogName");
        o
    }

    /// The pooled UIImageNibPlaceholder of an SF Symbol
    pub fn image_placeholder(&mut self, name: &str) -> usize {
        if let Some(&o) = self.images.get(name) {
            return o;
        }
        let o = self.image_nib(name, true);
        self.images.insert(name.into(), o);
        o
    }

    /// A button state's NSNumber, pooled across all buttons
    pub fn state_num(&mut self, v: i64) -> usize {
        if let Some(&o) = self.state_nums.get(&v) {
            return o;
        }
        let o = self.new_obj("NSNumber");
        self.add_i8(o, "NS.intval", v);
        self.state_nums.insert(v, o);
        o
    }

    pub fn proxy(&mut self, ident: &str) -> usize {
        let p = self.new_obj("UIProxyObject");
        self.add_str(p, "UIProxiedObjectIdentifier", ident);
        p
    }

    /// The nib's root keys after the connections: four shared lists, the key-value pairs and the format version
    pub fn root_tail(&mut self, root: usize, empty: usize, kv: Option<usize>) {
        for key in ["UINibVisibleWindowsKey", "UINibAccessibilityConfigurationsKey", "UINibTraitStorageListsKey"] {
            self.add_ref(root, key, empty);
        }
        self.add_ref(root, "UINibKeyValuePairsKey", kv.unwrap_or(empty));
        self.add_i8(root, "IBUINibLNEVersionKey", 1);
    }

    pub fn finalize(&self) -> R<Vec<u8>> {
        if self.objs.iter().flat_map(|o| &o.values).any(|(_, v)| matches!(v, Val::Ref(r) if *r >= self.objs.len())) {
            return crash("'list' object has no attribute 'idx'");
        }
        nib::finalize(&self.objs, b"LNE\0").map_err(Fail::Crash)
    }
}

pub fn geom(nums: &[f64]) -> Val {
    let mut d = vec![7u8];
    nums.iter().for_each(|n| d.extend(n.to_le_bytes()));
    Val::Data(d)
}

/// `float()` of an attribute, failing as the original did on a missing or malformed value
pub fn pf(v: Option<&str>) -> R<f64> {
    match v {
        None => crash("float() argument must be a string or a real number, not 'NoneType'"),
        Some(s) => super::py::float(s).map_or_else(|| crash(format!("could not convert string to float: {}", repr_str(s))), Ok),
    }
}

pub fn pi(v: Option<&str>) -> R<i64> {
    match v {
        None => crash("int() argument must be a string, a bytes-like object or a real number, not 'NoneType'"),
        Some(s) => super::py::int(s).map_or_else(|| crash(format!("invalid literal for int() with base 10: {}", repr_str(s))), Ok),
    }
}

/// Python's `sorted(items, key=...)` where the key may be None: comparing None raises
fn sort_by_opt<T: Clone>(items: &[T], key: impl Fn(&T) -> Option<String>) -> R<Vec<T>> {
    if items.len() > 1 && items.iter().any(|i| key(i).is_none()) {
        return crash("'<' not supported between instances of 'NoneType' and 'str'");
    }
    let mut v = items.to_vec();
    v.sort_by_key(|i| key(i));
    Ok(v)
}

/// `sorted()` of (text, object) tuples: equal texts with different objects cannot be ordered
fn sort_pairs<T: Clone>(items: &[(String, T)], same: impl Fn(&T, &T) -> bool) -> R<Vec<(String, T)>> {
    let mut v = items.to_vec();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    if v.windows(2).any(|w| w[0].0 == w[1].0 && !same(&w[0].1, &w[1].1)) {
        return crash("'<' not supported between instances of 'Obj' and 'Obj'");
    }
    Ok(v)
}

/// The runtime class name of a customClass, mangled with its module as Apple's ibtool does
pub fn swift_class(ctx: &Ctx, el: &El) -> Option<String> {
    let cls = el.get("customClass").filter(|c| !c.is_empty())?;
    let module = if el.get("customModuleProvider") == Some("target") && ctx.module.as_deref().is_some_and(|m| !m.is_empty()) { ctx.module.as_deref() } else { el.get("customModule") };
    Some(match module.filter(|m| !m.is_empty()) {
        Some(m) => format!("_TtC{}{m}{}{cls}", m.chars().count(), cls.chars().count()),
        None => cls.into(),
    })
}

fn read_doc(path: &str) -> R<El> {
    let bytes = std::fs::read(path).map_err(|e| Fail::Crash(oserror(&e, path)))?;
    super::xmltree::parse(&bytes).map_err(|e| match e {
        super::xmltree::XmlErr::Parse(m) => Fail::Refuse(m),
        super::xmltree::XmlErr::Lookup(m) => Fail::Crash(m),
    })
}

/// Python's OSError text: [Errno N] message: 'path'
fn oserror(e: &std::io::Error, path: &str) -> String {
    let msg = e.to_string();
    let msg = msg.split(" (os error").next().unwrap_or(&msg);
    format!("[Errno {}] {msg}: {}", e.raw_os_error().unwrap_or(0), repr_str(path))
}

/// Compiles one xib to nib bytes (MacOSX.Cocoa documents: mac/)
pub fn compile_xib(ctx: &Ctx, path: &str) -> R<Vec<u8>> {
    let doc = read_doc(path)?;
    if doc.get("targetRuntime") == Some("MacOSX.Cocoa") {
        return mac::compile(ctx, &doc, path);
    }
    xib::compile(ctx, &doc, path)
}

/// A .storyboard's .storyboardc in `dir` (Xcode's CompileStoryboard); user strings are localizable when the output
/// lands in an .lproj and the storyboard is no launch screen
pub fn compile_storyboard(ctx: &Ctx, path: &str, dir: &str) -> R<String> {
    let doc = read_doc(path)?;
    if !matches!(doc.get("targetRuntime"), Some("iOS.CocoaTouch" | "iOS.CocoaTouch.iPad")) {
        refuse!("{path}: targetRuntime {} is not iOS.CocoaTouch", repr_opt(doc.get("targetRuntime")));
    }
    let mut ctx = ctx.clone();
    ctx.localize = doc.get("launchScreen") != Some("YES") && absolute(dir).components().any(|c| c.as_os_str().to_string_lossy().ends_with(".lproj"));
    storyboard::compile(&mut ctx, &doc, path, dir)
}

fn absolute(p: &str) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p))
}

/// Xcode's LinkStoryboards: each .storyboardc copied into `out`, keeping its .lproj parent
pub fn link_storyboards(out: &str, sources: &[String]) -> std::io::Result<()> {
    for src in sources {
        let parent = absolute(src).parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let dest_dir = if parent.ends_with(".lproj") { Path::new(out).join(parent) } else { PathBuf::from(out) };
        let base = if src.ends_with('/') || src.ends_with('\\') { "" } else { src.rsplit(['/', '\\']).next().unwrap_or("") };
        std::fs::create_dir_all(&dest_dir)?;
        copy_tree(Path::new(src), &dest_dir.join(base))?;
    }
    Ok(())
}

fn copy_tree(src: &Path, dest: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dest.join(e.file_name());
        if std::fs::metadata(e.path())?.is_dir() {
            copy_tree(&e.path(), &to)?;
        } else {
            std::fs::copy(e.path(), &to)?;
            let mtime = std::fs::metadata(e.path())?.modified()?;
            std::fs::File::options().write(true).open(&to)?.set_modified(mtime)?;
        }
    }
    Ok(())
}

/// SwiftPM compiles a target's IB files into its resource bundle, whose module is `<package>_<target>`; the classes
/// live in the target's own module. Swift Build's intermediate paths (…/Intermediates.noindex/<package>.build/…)
/// name the package.
fn swift_module(module: &str, argv: &[String]) -> String {
    for a in argv {
        let parts: Vec<&str> = a.split('/').collect();
        let Some(i) = parts[..parts.len() - 1].iter().position(|p| *p == "Intermediates.noindex") else { continue };
        let pkg = parts[i + 1].strip_suffix(".build").unwrap_or(parts[i + 1]);
        if let Some(target) = module.strip_prefix(&format!("{pkg}_")) {
            let m: String = target.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
            return if m.starts_with(|c: char| c.is_ascii_digit()) { format!("_{m}") } else { m };
        }
    }
    module.into()
}

fn deployment_target(text: &str) -> Option<(u64, u64)> {
    let parts: Vec<&str> = text.split('.').collect();
    if !parts.iter().all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit())) {
        return None;
    }
    Some((parts[0].parse().ok()?, parts.get(1).map_or(Some(0), |p| p.parse().ok())?))
}

const VALUE_FLAGS: [&str; 8] = ["--module", "--output-partial-info-plist", "--minimum-deployment-target", "--output-format", "--compilation-directory", "--target-device", "--flatten", "--sdk"];
const BARE_FLAGS: [&str; 7] = ["--errors", "--warnings", "--notices", "--auto-activate-custom-fonts", "--reference-external-strings-file", "--compile", "--link"];

#[derive(Debug, Clone)]
pub(crate) struct TopBarButtonItem {
    pub id: String,
    pub title: Option<String>,
    pub style: Option<String>,
    pub system_item: Option<String>,
    pub enabled: bool,
    pub image: Option<(String, bool)>,
    pub actions: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub(crate) struct NavItemSpec {
    pub id: String,
    pub title: Option<String>,
    pub left_id: Option<String>,
    pub right_id: Option<String>,
}

const BAR_SYSTEM_ITEMS: [(&str, i64); 23] = [
    ("done", 0), ("cancel", 1), ("edit", 2), ("save", 3), ("add", 4), ("flexibleSpace", 5), ("fixedSpace", 6),
    ("compose", 7), ("reply", 8), ("action", 9), ("organize", 10), ("bookmarks", 11), ("search", 12), ("refresh", 13),
    ("stop", 14), ("camera", 15), ("trash", 16), ("play", 17), ("pause", 18), ("rewind", 19), ("fastForward", 20),
    ("undo", 21), ("redo", 22),
];

fn parse_bar_button_item(el: &El) -> Option<TopBarButtonItem> {
    let id = el.get("id")?.to_string();
    let image = if let Some(name) = el.get("image") {
        Some((name.to_string(), el.get("catalog") == Some("system")))
    } else if let Some(ir) = el.find("imageReference[@key='image']") {
        ir.get("image").map(|name| (name.to_string(), ir.get("catalog") == Some("system")))
    } else {
        None
    };
    let actions = el
        .findall("connections/action")
        .into_iter()
        .filter_map(|a| Some((a.get("selector")?.to_string(), a.get("destination")?.to_string())))
        .collect();
    Some(TopBarButtonItem {
        id,
        title: el.get("title").map(String::from),
        style: el.get("style").map(String::from),
        system_item: el.get("systemItem").map(String::from),
        enabled: el.get("enabled") != Some("NO"),
        image,
        actions,
    })
}

fn strip_connection_id(xml: &str, id: &str) -> String {
    let eid = regex_lite::escape(id);
    let mut out = xml.to_string();
    for tag in ["outlet", "outletCollection", "action"] {
        if let Ok(re) = regex_lite::Regex::new(&format!(r#"(?s)<{tag}\b[^>]*\bdestination="{eid}"[^>]*(?:/\s*>|>.*?</{tag}>)"#)) {
            out = re.replace_all(&out, "").into_owned();
        }
    }
    out
}

fn strip_element_connections(xml: &str, id: &str) -> String {
    let needle = format!(r#"id="{id}""#);
    let bytes = xml.as_bytes();
    let mut out = String::with_capacity(xml.len());
    let mut cursor = 0usize;
    let mut search_from = 0usize;
    while let Some(rel) = xml[search_from..].find(&needle) {
        let pos = search_from + rel;
        if pos == 0 || !bytes[pos - 1].is_ascii_whitespace() {
            search_from = pos + needle.len();
            continue;
        }
        let Some(tag_start) = xml[..pos].rfind('<') else {
            search_from = pos + needle.len();
            continue;
        };
        if bytes.get(tag_start + 1).is_some_and(|&b| b == b'/' || b == b'!' || b == b'?') {
            search_from = pos + needle.len();
            continue;
        }
        let Some(tag_end_rel) = xml[pos..].find('>') else {
            break;
        };
        let tag_end = pos + tag_end_rel;
        if tag_end > tag_start && bytes[tag_end - 1] == b'/' {
            search_from = tag_end + 1;
            continue;
        }
        let mut i = tag_end + 1;
        let mut depth = 1i32;
        while i < bytes.len() && depth > 0 {
            let Some(lt_rel) = xml[i..].find('<') else { break };
            let lt = i + lt_rel;
            if xml[lt..].starts_with("<!--") {
                if let Some(end_c) = xml[lt + 4..].find("-->") {
                    i = lt + 4 + end_c + 3;
                    continue;
                }
                break;
            }
            let Some(gt_rel) = xml[lt..].find('>') else { break };
            let gt = lt + gt_rel;
            let inner = &xml[lt + 1..gt];
            let is_close = inner.starts_with('/');
            let is_self = !is_close && inner.ends_with('/');
            if inner.starts_with('!') || inner.starts_with('?') {
                i = gt + 1;
                continue;
            }
            if is_close {
                depth -= 1;
                i = gt + 1;
                continue;
            }
            let tag_name = inner.split(|c: char| c.is_ascii_whitespace() || c == '/').next().unwrap_or("");
            if depth == 1 && tag_name == "connections" {
                if is_self {
                    out.push_str(&xml[cursor..lt]);
                    cursor = gt + 1;
                    i = gt + 1;
                    continue;
                }
                let mut j = gt + 1;
                let mut cdepth = 1i32;
                while j < bytes.len() && cdepth > 0 {
                    let Some(clt_rel) = xml[j..].find('<') else { break };
                    let clt = j + clt_rel;
                    if xml[clt..].starts_with("<!--") {
                        if let Some(end_c) = xml[clt + 4..].find("-->") {
                            j = clt + 4 + end_c + 3;
                            continue;
                        }
                        break;
                    }
                    let Some(cgt_rel) = xml[clt..].find('>') else { break };
                    let cgt = clt + cgt_rel;
                    let cinner = &xml[clt + 1..cgt];
                    if cinner.starts_with('/') {
                        cdepth -= 1;
                    } else if !cinner.ends_with('/') && !cinner.starts_with('!') && !cinner.starts_with('?') {
                        cdepth += 1;
                    }
                    j = cgt + 1;
                }
                out.push_str(&xml[cursor..lt]);
                cursor = j;
                i = j;
                continue;
            }
            if !is_self {
                depth += 1;
            }
            i = gt + 1;
        }
        search_from = i.max(tag_end + 1);
    }
    out.push_str(&xml[cursor..]);
    out
}

fn collect_element_ids(el: &El, out: &mut Vec<String>) {
    if let Some(id) = el.get("id") {
        if !out.iter().any(|x| x == id) {
            out.push(id.to_string());
        }
    }
    for kid in &el.kids {
        collect_element_ids(kid, out);
    }
}

/// Extracts top-level `<barButtonItem>` children of `<objects>` plus any nested `<barButtonItem>` /
/// `<navigationItem>` elements referenced by `IBFilesOwner` outlets, returning a stripped XML copy
/// suitable for sweetpad's ibtool along with the objects and outlets to re-inject into the nib.
pub(crate) fn strip_top_level_bar_button_items(xml: &str) -> Option<(String, Vec<TopBarButtonItem>, Vec<(String, String)>)> {
    let (stripped, items, _navs, outlets) = strip_unsupported_xib_bar_and_nav_items(xml)?;
    Some((stripped, items, outlets))
}

pub(crate) fn strip_unsupported_xib_bar_and_nav_items(
    xml: &str,
) -> Option<(String, Vec<TopBarButtonItem>, Vec<NavItemSpec>, Vec<(String, String)>)> {
    let doc = super::xmltree::parse(xml.as_bytes()).ok()?;
    let objects = doc.find("objects")?;
    let mut top_bar_ids: Vec<String> = vec![];
    let mut items: Vec<TopBarButtonItem> = vec![];
    let mut navs: Vec<NavItemSpec> = vec![];
    let mut nav_bar_descendant_ids: Vec<String> = vec![];
    let mut has_other_top_level = false;

    for child in &objects.kids {
        if child.tag == "barButtonItem" {
            let item = parse_bar_button_item(child)?;
            top_bar_ids.push(item.id.clone());
            items.push(item);
        } else if child.tag != "placeholder" {
            has_other_top_level = true;
        }
    }
    if !has_other_top_level {
        return None;
    }

    // Sweetpad's ibtool does not emit objects inside <navigationBar><items>; collect all descendant
    // IDs so both incoming outlets and outgoing <connections> inside <items> are stripped upfront.
    for nb in objects.iter_tag("navigationBar") {
        for items_el in nb.findall("items") {
            collect_element_ids(items_el, &mut nav_bar_descendant_ids);
        }
    }

    // Collect IBFilesOwner outlets so we also catch nested <barButtonItem> / <navigationItem>
    // (e.g. inside <navigationBar><items>) that sweetpad's ibtool does not emit into its id table.
    let mut all_owner_outlets: Vec<(String, String)> = vec![];
    for ph in objects.findall("placeholder") {
        if ph.get("placeholderIdentifier") == Some("IBFilesOwner") {
            for oc in ph.findall("connections/outlet") {
                if let (Some(prop), Some(dst)) = (oc.get("property"), oc.get("destination")) {
                    all_owner_outlets.push((prop.to_string(), dst.to_string()));
                }
            }
        }
    }
    for el in objects.iter_tag("barButtonItem") {
        if let Some(item) = parse_bar_button_item(el) {
            let referenced = all_owner_outlets.iter().any(|(_, d)| d == &item.id);
            let in_nav = nav_bar_descendant_ids.iter().any(|d| d == &item.id);
            if (referenced || (in_nav && !item.actions.is_empty())) && !items.iter().any(|x| x.id == item.id) {
                items.push(item);
            }
        }
    }
    for el in objects.iter_tag("navigationItem") {
        let Some(id) = el.get("id").map(String::from) else { continue };
        if all_owner_outlets.iter().any(|(_, d)| d == &id) {
            let left_id = el.find("barButtonItem[@key='leftBarButtonItem']").and_then(|b| b.get("id")).map(String::from);
            let right_id = el.find("barButtonItem[@key='rightBarButtonItem']").and_then(|b| b.get("id")).map(String::from);
            navs.push(NavItemSpec {
                id,
                title: el.get("title").map(String::from),
                left_id,
                right_id,
            });
        }
    }

    if items.is_empty() && navs.is_empty() && nav_bar_descendant_ids.is_empty() {
        return None;
    }

    let mut outlets = vec![];
    for (prop, dst) in all_owner_outlets {
        if items.iter().any(|i| i.id == dst) || navs.iter().any(|n| n.id == dst) {
            outlets.push((prop, dst));
        }
    }

    let mut stripped = xml.to_string();
    for id in &top_bar_ids {
        let eid = regex_lite::escape(id);
        let pair = regex_lite::Regex::new(&format!(r#"(?s)<barButtonItem\b[^>]*\bid="{eid}"[^>]*>.*?</barButtonItem>"#)).ok()?;
        let self_closing = regex_lite::Regex::new(&format!(r#"<barButtonItem\b[^>]*\bid="{eid}"[^>]*/\s*>"#)).ok()?;
        let next = self_closing.replace_all(&stripped, "").into_owned();
        stripped = pair.replace_all(&next, "").into_owned();
    }
    for item in &items {
        stripped = strip_connection_id(&stripped, &item.id);
        stripped = strip_element_connections(&stripped, &item.id);
    }
    for nav in &navs {
        stripped = strip_connection_id(&stripped, &nav.id);
        stripped = strip_element_connections(&stripped, &nav.id);
    }
    for id in &nav_bar_descendant_ids {
        stripped = strip_connection_id(&stripped, id);
        stripped = strip_element_connections(&stripped, id);
    }
    Some((stripped, items, navs, outlets))
}

/// Injects stripped `UIBarButtonItem` / `UINavigationItem` objects, their `IBFilesOwner` outlet
/// connections, and their action connections into an existing compiled iOS `NIBArchive`.
pub(crate) fn inject_top_level_bar_button_items(raw: &[u8], items: &[TopBarButtonItem], outlets: &[(String, String)]) -> Result<Vec<u8>, String> {
    inject_bar_and_nav_items(raw, items, &[], outlets)
}

pub(crate) fn inject_bar_and_nav_items(
    raw: &[u8],
    items: &[TopBarButtonItem],
    navs: &[NavItemSpec],
    outlets: &[(String, String)],
) -> Result<Vec<u8>, String> {
    let mut a = nib::Archive::parse(raw)?;
    let mut objs: Vec<(usize, Vec<(String, nib::Val)>)> = a
        .objects
        .iter()
        .map(|o| (o.class, o.values.clone().map(|vi| (a.keys[a.values[vi].key].clone(), a.values[vi].val.clone())).collect()))
        .collect();
    let mut classes = a.classes.clone();
    let find_root_ref = |objs: &[(usize, Vec<(String, nib::Val)>)], key: &str| -> Option<usize> {
        objs.first()?.1.iter().find(|(k, _)| k == key).and_then(|(_, v)| match v {
            nib::Val::Ref(r) => Some(*r),
            _ => None,
        })
    };
    let top_arr = find_root_ref(&objs, "UINibTopLevelObjectsKey").ok_or("missing UINibTopLevelObjectsKey")?;
    let obj_arr = find_root_ref(&objs, "UINibObjectsKey").ok_or("missing UINibObjectsKey")?;
    let mut conn_arr = find_root_ref(&objs, "UINibConnectionsKey").ok_or("missing UINibConnectionsKey")?;

    let find_proxy = |objs: &[(usize, Vec<(String, nib::Val)>)], classes: &[(Vec<u8>, Vec<u32>)], ident: &str| -> Option<usize> {
        for (idx, (cls_idx, vals)) in objs.iter().enumerate() {
            let cname = classes.get(*cls_idx).map(|(n, _)| n.as_slice()).unwrap_or(&[]);
            if cname != b"UIProxyObject\0" {
                continue;
            }
            for (k, v) in vals {
                if k == "UIProxiedObjectIdentifier" {
                    if let nib::Val::Ref(sidx) = v {
                        if let Some((_, svals)) = objs.get(*sidx) {
                            if svals.iter().any(|(sk, sv)| sk == "NS.bytes" && matches!(sv, nib::Val::Data(d) if d.as_slice() == ident.as_bytes())) {
                                return Some(idx);
                            }
                        }
                    }
                }
            }
        }
        None
    };
    let files_owner = find_proxy(&objs, &classes, "IBFilesOwner");
    let first_responder = find_proxy(&objs, &classes, "IBFirstResponder");

    let mut ensure_class = |name: &str| -> usize {
        let mut raw_name = name.as_bytes().to_vec();
        raw_name.push(0);
        if let Some(idx) = classes.iter().position(|(n, _)| *n == raw_name) {
            return idx;
        }
        classes.push((raw_name, vec![]));
        classes.len() - 1
    };

    let mut add_obj = |objs: &mut Vec<(usize, Vec<(String, nib::Val)>)>, cls_idx: usize, vals: Vec<(String, nib::Val)>| -> usize {
        objs.push((cls_idx, vals));
        objs.len() - 1
    };
    let ns_string_cls = ensure_class("NSString");
    let bar_cls = ensure_class("UIBarButtonItem");
    let nav_cls = ensure_class("UINavigationItem");
    let img_cls = ensure_class("UIImageNibPlaceholder");
    let outlet_cls = ensure_class("UIRuntimeOutletConnection");
    let event_cls = ensure_class("UIRuntimeEventConnection");
    let ns_array_cls = ensure_class("NSArray");

    let mut id_to_obj: HashMap<String, usize> = HashMap::new();
    for item in items {
        let mut vals: Vec<(String, nib::Val)> = vec![];
        if item.enabled {
            vals.push(("UIEnabled".into(), nib::Val::False));
        }
        if let Some(sys) = item.system_item.as_deref() {
            let n = BAR_SYSTEM_ITEMS.iter().find(|(k, _)| *k == sys).map(|(_, v)| *v).unwrap_or(0);
            vals.push(("UIIsSystemItem".into(), nib::Val::False));
            vals.push(("UISystemItem".into(), nib::Val::I8(n)));
            if sys == "flexibleSpace" {
                vals.push(("UIHidesSharedBG".into(), nib::Val::False));
            } else {
                vals.push(("UIStyle".into(), nib::Val::I8(if item.style.as_deref() == Some("done") { 2 } else { 1 })));
            }
        } else {
            vals.push(("UIStyle".into(), nib::Val::I8(if item.style.as_deref() == Some("done") { 2 } else { 1 })));
            if let Some(title) = &item.title {
                let s = add_obj(&mut objs, ns_string_cls, vec![("NS.bytes".into(), nib::Val::Data(title.as_bytes().to_vec()))]);
                vals.push(("UITitle".into(), nib::Val::Ref(s)));
            }
            if let Some((img_name, is_sym)) = &item.image {
                let side = if *is_sym { 0.0f32 } else { 1.0f32 };
                let s = add_obj(&mut objs, ns_string_cls, vec![("NS.bytes".into(), nib::Val::Data(img_name.as_bytes().to_vec()))]);
                let mut ivals = vec![
                    ("UIImageWidth".into(), nib::Val::F32(side)),
                    ("UIImageHeight".into(), nib::Val::F32(side)),
                    ("UIResourceName".into(), nib::Val::Ref(s)),
                    ("UISystemSymbolResourceName".into(), if *is_sym { nib::Val::Ref(s) } else { nib::Val::Nil }),
                    ("UISymbolImageConfiguration".into(), nib::Val::Nil),
                    ("UIResourceCatalogName".into(), nib::Val::Nil),
                ];
                let img_obj = add_obj(&mut objs, img_cls, std::mem::take(&mut ivals));
                vals.push(("UIImage".into(), nib::Val::Ref(img_obj)));
            }
        }
        let bar_obj = add_obj(&mut objs, bar_cls, vals);
        objs[top_arr].1.push(("UINibEncoderEmptyKey".into(), nib::Val::Ref(bar_obj)));
        objs[obj_arr].1.push(("UINibEncoderEmptyKey".into(), nib::Val::Ref(bar_obj)));
        id_to_obj.insert(item.id.clone(), bar_obj);
    }
    for nav in navs {
        let mut vals: Vec<(String, nib::Val)> = vec![];
        if let Some(title) = &nav.title {
            let s = add_obj(&mut objs, ns_string_cls, vec![("NS.bytes".into(), nib::Val::Data(title.as_bytes().to_vec()))]);
            vals.push(("UITitle".into(), nib::Val::Ref(s)));
        }
        if let Some(lid) = &nav.left_id {
            if let Some(&lobj) = id_to_obj.get(lid) {
                vals.push(("UILeftBarButtonItem".into(), nib::Val::Ref(lobj)));
            }
        }
        if let Some(rid) = &nav.right_id {
            if let Some(&robj) = id_to_obj.get(rid) {
                vals.push(("UIRightBarButtonItem".into(), nib::Val::Ref(robj)));
            }
        }
        let nav_obj = add_obj(&mut objs, nav_cls, vals);
        objs[top_arr].1.push(("UINibEncoderEmptyKey".into(), nib::Val::Ref(nav_obj)));
        objs[obj_arr].1.push(("UINibEncoderEmptyKey".into(), nib::Val::Ref(nav_obj)));
        id_to_obj.insert(nav.id.clone(), nav_obj);
    }

    let mut new_conns: Vec<usize> = vec![];
    if let Some(fo) = files_owner {
        for (prop, dst_id) in outlets {
            if let Some(&bar_obj) = id_to_obj.get(dst_id) {
                let lbl = add_obj(&mut objs, ns_string_cls, vec![("NS.bytes".into(), nib::Val::Data(prop.as_bytes().to_vec()))]);
                let c = add_obj(
                    &mut objs,
                    outlet_cls,
                    vec![("UILabel".into(), nib::Val::Ref(lbl)), ("UISource".into(), nib::Val::Ref(fo)), ("UIDestination".into(), nib::Val::Ref(bar_obj))],
                );
                new_conns.push(c);
            }
        }
    }
    for item in items {
        let Some(&bar_obj) = id_to_obj.get(&item.id) else { continue };
        for (sel, dst) in &item.actions {
            let dest_obj = match dst.as_str() {
                "-1" => files_owner,
                "-2" => first_responder,
                _ => id_to_obj.get(dst).copied(),
            };
            if let Some(d) = dest_obj {
                let lbl = add_obj(&mut objs, ns_string_cls, vec![("NS.bytes".into(), nib::Val::Data(sel.as_bytes().to_vec()))]);
                let c = add_obj(
                    &mut objs,
                    event_cls,
                    vec![("UILabel".into(), nib::Val::Ref(lbl)), ("UISource".into(), nib::Val::Ref(bar_obj)), ("UIDestination".into(), nib::Val::Ref(d))],
                );
                new_conns.push(c);
            }
        }
    }
    if !new_conns.is_empty() {
        let shared = objs[0].1.iter().filter(|(_, v)| *v == nib::Val::Ref(conn_arr)).count() > 1;
        if shared {
            let cloned_vals = objs[conn_arr].1.clone();
            let fresh = add_obj(&mut objs, ns_array_cls, cloned_vals);
            if let Some((_, v)) = objs[0].1.iter_mut().find(|(k, _)| k == "UINibConnectionsKey") {
                *v = nib::Val::Ref(fresh);
            }
            conn_arr = fresh;
        }
        for c in new_conns {
            objs[conn_arr].1.push(("UINibEncoderEmptyKey".into(), nib::Val::Ref(c)));
        }
    }

    let mut keys: Vec<String> = vec![];
    a.objects.clear();
    a.values.clear();
    a.classes = classes;
    for (cls_idx, vals) in objs {
        let start = a.values.len();
        for (k, v) in vals {
            let ki = keys.iter().position(|x| x == &k).unwrap_or_else(|| {
                keys.push(k);
                keys.len() - 1
            });
            a.values.push(nib::Value { key: ki, val: v });
        }
        a.objects.push(nib::Object { class: cls_idx, values: start..a.values.len() });
    }
    a.keys = keys;
    let order = keyorder::key_order(&keyorder::first_use_order(&a));
    let remap: Vec<usize> = a.keys.iter().map(|k| order.iter().position(|o| o == k).unwrap()).collect();
    for v in &mut a.values {
        v.key = remap[v.key];
    }
    a.keys = order;
    let trailer = if raw.ends_with(b"LNE\0") { b"LNE\0".as_slice() } else { b"".as_slice() };
    a.encode(trailer)
}

pub(crate) fn normalize_unsupported_sweetpad_color_space(xml: &str, cs: &str) -> String {
    let out = xml.replace(&format!("customColorSpace=\"{cs}\""), "customColorSpace=\"sRGB\"");
    out.replace(&format!("colorSpace=\"{cs}\""), "colorSpace=\"custom\" customColorSpace=\"sRGB\"")
}

pub(crate) fn strip_unsupported_sweetpad_design_tag(xml: &str, tag: &str) -> String {
    let block = regex_lite::Regex::new(&format!(r"(?s)<{tag}\b[^>]*>.*?</{tag}>")).ok();
    let self_close = regex_lite::Regex::new(&format!(r"<{tag}\b[^>]*/>")).ok();
    let mut out = xml.to_string();
    if let Some(re) = block {
        out = re.replace_all(&out, "").into_owned();
    }
    if let Some(re) = self_close {
        out = re.replace_all(&out, "").into_owned();
    }
    out
}

pub(crate) fn strip_unsupported_sweetpad_variation_attr(xml: &str, attr: &str) -> String {
    let Ok(var_re) = regex_lite::Regex::new(r"<variation\b[^>]*>") else {
        return xml.to_string();
    };
    let eattr = regex_lite::escape(attr);
    let Ok(attr_re) = regex_lite::Regex::new(&format!(r#"\s+{eattr}="[^"]*""#)) else {
        return xml.to_string();
    };
    var_re
        .replace_all(xml, |caps: &regex_lite::Captures| {
            attr_re.replace_all(&caps[0], "").into_owned()
        })
        .into_owned()
}

pub(crate) fn strip_unsupported_sweetpad_constraint_attr(xml: &str, attr: &str) -> String {
    let Ok(con_re) = regex_lite::Regex::new(r"<constraint\b[^>]*>") else {
        return xml.to_string();
    };
    let attrs: &[&str] = if attr == "customClass" {
        &["customClass", "customModule", "customModuleProvider"]
    } else {
        &[attr]
    };
    let res: Vec<regex_lite::Regex> = attrs
        .iter()
        .filter_map(|a| {
            let ea = regex_lite::escape(a);
            regex_lite::Regex::new(&format!(r#"\s+{ea}="[^"]*""#)).ok()
        })
        .collect();
    if res.is_empty() {
        return xml.to_string();
    }
    con_re
        .replace_all(xml, |caps: &regex_lite::Captures| {
            let mut s = caps[0].to_string();
            for re in &res {
                s = re.replace_all(&s, "").into_owned();
            }
            s
        })
        .into_owned()
}

pub(crate) fn strip_unsupported_sweetpad_scene_object(xml: &str, tag: &str) -> String {
    let Ok(doc) = super::xmltree::parse(xml.as_bytes()) else {
        return xml.to_string();
    };
    let mut ids: Vec<String> = Vec::new();
    for objects in doc.iter_tag("objects") {
        for child in &objects.kids {
            if child.tag == tag {
                if let Some(id) = child.get("id").filter(|s| !s.is_empty()) {
                    if !ids.iter().any(|x| x == id) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }
    if ids.is_empty() {
        return xml.to_string();
    }
    let etag = regex_lite::escape(tag);
    let mut out = xml.to_string();
    for id in &ids {
        let eid = regex_lite::escape(id);
        if let Ok(sc) = regex_lite::Regex::new(&format!(r#"<{etag}\b[^>]*\bid="{eid}"[^>]*/\s*>"#)) {
            out = sc.replace_all(&out, "").into_owned();
        }
        if let Ok(pair) = regex_lite::Regex::new(&format!(r#"(?s)<{etag}\b[^>]*\bid="{eid}"[^>]*>.*?</{etag}>"#)) {
            out = pair.replace_all(&out, "").into_owned();
        }
        out = strip_connection_id(&out, id);
        out = strip_element_connections(&out, id);
    }
    out
}

pub(crate) fn inject_sweetpad_system_color_fallback(xml: &str, name: &str) -> String {
    let marker = format!(r#"<systemColor name="{name}""#);
    if xml.contains(&marker) {
        return xml.to_string();
    }
    let (r, g, b, a) = match name {
        "systemBackgroundColor" => ("1", "1", "1", "1"),
        "secondarySystemBackgroundColor" | "systemGroupedBackgroundColor" | "groupTableViewBackgroundColor" => {
            ("0.94901960784313721", "0.94901960784313721", "0.96862745098039216", "1")
        }
        "tertiarySystemBackgroundColor" | "secondarySystemGroupedBackgroundColor" => ("1", "1", "1", "1"),
        "tertiarySystemGroupedBackgroundColor" => ("0.94901960784313721", "0.94901960784313721", "0.96862745098039216", "1"),
        "labelColor" | "darkTextColor" => ("0", "0", "0", "1"),
        "secondaryLabelColor" => ("0.23529411764705882", "0.23529411764705882", "0.2627450980392157", "0.59999999999999998"),
        "tertiaryLabelColor" | "placeholderTextColor" => {
            ("0.23529411764705882", "0.23529411764705882", "0.2627450980392157", "0.29999999999999999")
        }
        "quaternaryLabelColor" => ("0.23529411764705882", "0.23529411764705882", "0.2627450980392157", "0.17999999999999999"),
        "lightTextColor" => ("1", "1", "1", "0.59999999999999998"),
        "separatorColor" => ("0.23529411764705882", "0.23529411764705882", "0.2627450980392157", "0.28999999999999998"),
        "opaqueSeparatorColor" => ("0.77647058823529413", "0.77647058823529413", "0.78431372549019607", "1"),
        "linkColor" | "systemBlueColor" => ("0", "0.47843137254901963", "1", "1"),
        "systemRedColor" => ("1", "0.23137254901960785", "0.18823529411764706", "1"),
        "systemGreenColor" => ("0.20392156862745098", "0.7803921568627451", "0.34901960784313724", "1"),
        "systemOrangeColor" => ("1", "0.58431372549019611", "0", "1"),
        "systemYellowColor" => ("1", "0.80000000000000004", "0", "1"),
        "systemPinkColor" => ("1", "0.17647058823529413", "0.33333333333333331", "1"),
        "systemPurpleColor" => ("0.68627450980392157", "0.32156862745098042", "0.87058823529411766", "1"),
        "systemTealColor" => ("0.18823529411764706", "0.69019607843137254", "0.7803921568627451", "1"),
        "systemIndigoColor" => ("0.34509803921568627", "0.33725490196078434", "0.83921568627450982", "1"),
        "systemMintColor" => ("0", "0.7803921568627451", "0.74509803921568629", "1"),
        "systemCyanColor" => ("0.19607843137254902", "0.67843137254901964", "0.90196078431372551", "1"),
        "systemBrownColor" => ("0.63529411764705879", "0.51764705882352946", "0.36862745098039218", "1"),
        "systemGrayColor" => ("0.55686274509803924", "0.55686274509803924", "0.57647058823529407", "1"),
        "systemGray2Color" => ("0.68235294117647061", "0.68235294117647061", "0.69803921568627447", "1"),
        "systemGray3Color" => ("0.7803921568627451", "0.7803921568627451", "0.80000000000000004", "1"),
        "systemGray4Color" => ("0.81960784313725488", "0.81960784313725488", "0.83921568627450982", "1"),
        "systemGray5Color" => ("0.89803921568627454", "0.89803921568627454", "0.91764705882352937", "1"),
        "systemGray6Color" => ("0.94901960784313721", "0.94901960784313721", "0.96862745098039216", "1"),
        _ => ("0.5", "0.5", "0.5", "1"),
    };
    let entry = format!(
        "        <systemColor name=\"{name}\">\n            <color red=\"{r}\" green=\"{g}\" blue=\"{b}\" alpha=\"{a}\" colorSpace=\"custom\" customColorSpace=\"sRGB\"/>\n        </systemColor>\n"
    );
    if let Some(pos) = xml.rfind("</resources>") {
        let mut out = String::with_capacity(xml.len() + entry.len());
        out.push_str(&xml[..pos]);
        out.push_str(&entry);
        out.push_str(&xml[pos..]);
        out
    } else if let Some(pos) = xml.rfind("</document>") {
        let block = format!("    <resources>\n{entry}    </resources>\n");
        let mut out = String::with_capacity(xml.len() + block.len());
        out.push_str(&xml[..pos]);
        out.push_str(&block);
        out.push_str(&xml[pos..]);
        out
    } else {
        xml.to_string()
    }
}

/// Rewrites an unsupported Interface Builder view tag (e.g. legacy `<webView>`) into a plain `<view>`
/// preserving standard `UIView` attributes, `id`, constraints, and connections (injecting `customClass`
/// for known UIKit/WebKit classes when absent) and stripping view-specific child tags like `<dataDetectorType>`.
pub(crate) fn replace_unsupported_sweetpad_view(xml: &str, tag: &str) -> String {
    const KEEP_ATTRS: [&str; 17] = [
        "key",
        "id",
        "opaque",
        "clipsSubviews",
        "multipleTouchEnabled",
        "contentMode",
        "translatesAutoresizingMaskIntoConstraints",
        "fixedFrame",
        "userInteractionEnabled",
        "hidden",
        "alpha",
        "tag",
        "customClass",
        "customModule",
        "customModuleProvider",
        "clearsContextBeforeDrawing",
        "autoresizesSubviews",
    ];
    let default_class = match tag {
        "webView" => Some("UIWebView"),
        "wkWebView" => Some("WKWebView"),
        "mapView" => Some("MKMapView"),
        "glkView" => Some("GLKView"),
        "mtkView" => Some("MTKView"),
        "scnView" => Some("SCNView"),
        "skView" => Some("SKView"),
        "arscnView" => Some("ARSCNView"),
        "datePicker" => Some("UIDatePicker"),
        "pickerView" => Some("UIPickerView"),
        "pageControl" => Some("UIPageControl"),
        "stepper" => Some("UIStepper"),
        _ => None,
    };
    let open_pat = format!(r"<{}(\s[^>]*)?(/?)>", regex_lite::escape(tag));
    let Ok(open_re) = regex_lite::Regex::new(&open_pat) else {
        return xml.to_string();
    };
    let Ok(attr_re) = regex_lite::Regex::new(r#"([A-Za-z0-9_:-]+)="([^"]*)""#) else {
        return xml.to_string();
    };
    let mut out = open_re
        .replace_all(xml, |caps: &regex_lite::Captures| {
            let raw_attrs = caps.get(1).map_or("", |m| m.as_str());
            let self_close = caps.get(2).map_or("", |m| m.as_str());
            let mut kept = String::new();
            let mut has_custom_class = false;
            for ac in attr_re.captures_iter(raw_attrs) {
                let k = &ac[1];
                let v = &ac[2];
                if KEEP_ATTRS.contains(&k) {
                    if k == "customClass" {
                        has_custom_class = true;
                    }
                    kept.push(' ');
                    kept.push_str(k);
                    kept.push_str("=\"");
                    kept.push_str(v);
                    kept.push('"');
                }
            }
            if !has_custom_class {
                if let Some(cls) = default_class {
                    kept.push_str(" customClass=\"");
                    kept.push_str(cls);
                    kept.push('"');
                }
            }
            format!("<view{kept}{self_close}>")
        })
        .into_owned();
    let close_from = format!("</{tag}>");
    if out.contains(&close_from) {
        out = out.replace(&close_from, "</view>");
    }
    if tag == "webView" {
        out = strip_unsupported_sweetpad_design_tag(&out, "dataDetectorType");
    } else if tag == "datePicker" {
        for child in ["locale", "date", "minimumDate", "maximumDate", "calendar"] {
            out = strip_unsupported_sweetpad_design_tag(&out, child);
        }
    }
    out
}

/// Retries a failed sweetpad xib/storyboard compile after stripping top-level `<barButtonItem>` objects,
/// unresolved bar/nav/sub-element connection sources & destinations, and unsupported color spaces (e.g.
/// `displayP3`), then re-injects real `UIBarButtonItem` / `UINavigationItem` objects into the output nib.
#[cfg(unix)]
fn retry_sweetpad_without_top_level_bar_button_items(real: &Path, argv: &[String], initial_err: &str) -> Option<i32> {
    use std::os::unix::process::CommandExt;
    let (in_idx, out_path) = if let Some(pos) = argv.iter().position(|a| a == "--compile") {
        let out = argv.get(pos + 1)?;
        let idx = argv
            .get(pos + 2)
            .filter(|a| a.ends_with(".xib") || a.ends_with(".storyboard"))
            .map(|_| pos + 2)
            .or_else(|| argv.iter().rposition(|a| a.ends_with(".xib") || a.ends_with(".storyboard")))?;
        (idx, Some(out.as_str()))
    } else if argv.iter().any(|a| a == "--compilation-directory") {
        let idx = argv.iter().rposition(|a| a.ends_with(".xib") || a.ends_with(".storyboard"))?;
        (idx, None)
    } else {
        return None;
    };
    let in_path = argv.get(in_idx)?;
    let is_xib = in_path.ends_with(".xib");
    if !is_xib && !in_path.ends_with(".storyboard") {
        return None;
    }
    let xml = std::fs::read_to_string(in_path).ok()?;
    let (mut stripped, items, navs, outlets) = if is_xib && out_path.is_some() {
        strip_unsupported_xib_bar_and_nav_items(&xml).unwrap_or_else(|| (xml.clone(), vec![], vec![], vec![]))
    } else {
        (xml.clone(), vec![], vec![], vec![])
    };
    let mut changed = stripped != xml;
    let tmp_dir = std::env::temp_dir().join(format!("x86sim-ibtool-strip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).ok()?;
    let file_name = Path::new(in_path).file_name()?;
    let tmp = tmp_dir.join(file_name);
    let mut retry_argv = argv.to_vec();
    retry_argv[in_idx] = tmp.to_string_lossy().into_owned();
    let missing_re = regex_lite::Regex::new(r"the connection (destination|source) ([A-Za-z0-9_-]+) isn't in this nib").ok()?;
    let color_space_re = regex_lite::Regex::new(r"the color space ([A-Za-z0-9_]+) isn't one SweetPad's ibtool \w+ yet").ok()?;
    let design_tag_re = regex_lite::Regex::new(r"<([A-Za-z0-9_]+)> in <[A-Za-z0-9_]+>[^'\n]*isn't something SweetPad's ibtool \w+ yet").ok()?;
    let missing_sys_color_re = regex_lite::Regex::new(r"the system color ([A-Za-z0-9_]+) has no fallback in the document").ok()?;
    let unsupported_scene_obj_re = regex_lite::Regex::new(r"unsupported scene object <([A-Za-z0-9_]+)>").ok()?;
    let unsupported_view_re = regex_lite::Regex::new(r"<([A-Za-z0-9_]+)> isn't a view SweetPad's ibtool \w+ yet").ok()?;
    let unsupported_variation_attr_re = regex_lite::Regex::new(r"unsupported variation attribute ([A-Za-z0-9_]+)").ok()?;
    let unsupported_constraint_attr_re = regex_lite::Regex::new(r"the constraint [A-Za-z0-9_-]+'s ([A-Za-z0-9_]+) isn't something SweetPad's ibtool \w+ yet").ok()?;

    let strip_from_err = |cur: &mut String, combined: &str| -> bool {
        let mut found_any = false;
        for cap in missing_re.captures_iter(combined) {
            let kind = &cap[1];
            let id = &cap[2];
            let next = if kind == "source" {
                strip_element_connections(cur, id)
            } else {
                strip_connection_id(cur, id)
            };
            if next != *cur {
                *cur = next;
                found_any = true;
            }
        }
        for cap in color_space_re.captures_iter(combined) {
            let cs = &cap[1];
            let next = normalize_unsupported_sweetpad_color_space(cur, cs);
            if next != *cur {
                *cur = next;
                found_any = true;
            }
        }
        for cap in design_tag_re.captures_iter(combined) {
            let tag = &cap[1];
            if tag == "userGuides"
                || (tag.starts_with("simulated") && tag.ends_with("Metrics"))
                || tag.ends_with("ContentConfiguration")
                || tag == "backgroundConfiguration"
                || tag == "dataDetectorType"
                || tag == "wkWebViewConfiguration"
                || matches!(tag, "locale" | "date" | "minimumDate" | "maximumDate" | "calendar")
            {
                let next = strip_unsupported_sweetpad_design_tag(cur, tag);
                if next != *cur {
                    *cur = next;
                    found_any = true;
                }
            }
        }
        for cap in missing_sys_color_re.captures_iter(combined) {
            let color = &cap[1];
            let next = inject_sweetpad_system_color_fallback(cur, color);
            if next != *cur {
                *cur = next;
                found_any = true;
            }
        }
        for cap in unsupported_scene_obj_re.captures_iter(combined) {
            let tag = &cap[1];
            let next = strip_unsupported_sweetpad_scene_object(cur, tag);
            if next != *cur {
                *cur = next;
                found_any = true;
            }
        }
        for cap in unsupported_view_re.captures_iter(combined) {
            let tag = &cap[1];
            let next = replace_unsupported_sweetpad_view(cur, tag);
            if next != *cur {
                *cur = next;
                found_any = true;
            }
        }
        for cap in unsupported_variation_attr_re.captures_iter(combined) {
            let attr = &cap[1];
            let next = strip_unsupported_sweetpad_variation_attr(cur, attr);
            if next != *cur {
                *cur = next;
                found_any = true;
            }
        }
        for cap in unsupported_constraint_attr_re.captures_iter(combined) {
            let attr = &cap[1];
            let next = strip_unsupported_sweetpad_constraint_attr(cur, attr);
            if next != *cur {
                *cur = next;
                found_any = true;
            }
        }
        found_any
    };

    if strip_from_err(&mut stripped, initial_err) {
        changed = true;
    }
    if !changed {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return None;
    }

    let mut succeeded = false;
    let mut last_err = String::new();
    for _attempt in 0..32 {
        std::fs::write(&tmp, &stripped).ok()?;
        let out = std::process::Command::new(real).arg0("ibtool").args(&retry_argv).output().ok()?;
        if out.status.success() {
            succeeded = true;
            break;
        }
        let combined = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        last_err = combined.trim().to_string();
        if !strip_from_err(&mut stripped, &combined) {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            if !last_err.is_empty() {
                eprintln!("warning: ibtool: retry on {in_path} failed: {last_err}");
            }
            return None;
        }
    }
    let _ = std::fs::remove_dir_all(&tmp_dir);
    if !succeeded {
        if !last_err.is_empty() {
            eprintln!("warning: ibtool: retry on {in_path} exhausted attempts: {last_err}");
        }
        return None;
    }
    if let Some(out_path) = out_path {
        if !items.is_empty() || !navs.is_empty() {
            let raw = std::fs::read(out_path).ok()?;
            let patched = match inject_bar_and_nav_items(&raw, &items, &navs, &outlets) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("warning: ibtool: nib injection failed for {out_path}: {e}");
                    return None;
                }
            };
            std::fs::write(out_path, patched).ok()?;
            eprintln!(
                "warning: ibtool: injected {} <barButtonItem> and {} <navigationItem> object(s) into {}",
                items.len(),
                navs.len(),
                out_path
            );
        } else {
            eprintln!("warning: ibtool: retried sweetpad compile with normalized xib for {}", out_path);
        }
    } else {
        eprintln!("warning: ibtool: retried sweetpad compile with normalized input for {}", in_path);
    }
    Some(0)
}

/// What sweetpad's ibtool makes of a refused compile, when Swift Build is installed (not in strict mode)
#[cfg(not(unix))]
fn fallback(_argv: &[String], _err: &str) -> Option<i32> {
    None
}

#[cfg(unix)]
fn fallback(argv: &[String], err: &str) -> Option<i32> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    if std::env::var("X86SIM_IBTOOL_STRICT").as_deref() == Ok("1") {
        return None;
    }
    // Swift Build runs build tasks with its own environment (no swiftbuild dir of its own): setup leaves a `sweetpad` link
    // next to the SDK's ibtool wrappers; also allow explicit X86SIM_SWEETPAD or PATH lookup for xtool/CI environments.
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(env_sp) = std::env::var_os("X86SIM_SWEETPAD").filter(|v| !v.is_empty()) {
        cands.push(PathBuf::from(env_sp));
    }
    cands.extend(super::tools::dirs(super::tools::Place::SdkPlatforms).into_iter().map(|d| d.join("sweetpad")));
    cands.push(super::setup::swiftbuild::swiftbuild_dir().join("current/sweetpad"));
    if let Some(p) = super::which("sweetpad") {
        cands.push(p);
    }
    let exec = |p: &PathBuf| std::fs::metadata(p).is_ok_and(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0);
    let sp = cands.into_iter().find(exec)?;
    eprintln!("warning: ibtool: {err}; compiled with sweetpad's ibtool instead (loads in UIKit, not byte-identical to Apple's ibtool)");
    // sweetpad is one binary for its tools: it acts as the one argv[0] names.
    // Capture output first so a recovered retry never emits stale `error:` lines to Swift Build.
    let real = std::fs::canonicalize(&sp).unwrap_or(sp);
    let out = std::process::Command::new(&real).arg0("ibtool").args(argv).output().ok()?;
    let code = out.status.code().unwrap_or_else(|| 256 - out.status.signal().unwrap_or(0)) & 0xff;
    if code != 0 {
        let combined = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if let Some(rc) = retry_sweetpad_without_top_level_bar_button_items(&real, argv, &combined) {
            return Some(rc);
        }
    }
    let _ = std::io::Write::write_all(&mut std::io::stdout(), &out.stdout);
    let _ = std::io::Write::write_all(&mut std::io::stderr(), &out.stderr);
    Some(code)
}

fn failed(argv: &[String], e: Fail) -> i32 {
    match e {
        Fail::Refuse(m) => fallback(argv, &m).unwrap_or_else(|| {
            eprintln!("error: ibtool: {m}");
            1
        }),
        Fail::Crash(m) => {
            eprintln!("ibtool: {m}");
            1
        }
    }
}

/// The empty partial Info.plist Xcode's build expects, for every --output-partial-info-plist
fn partial_plists(argv: &[String]) -> R<()> {
    for (j, a) in argv.iter().enumerate().filter(|(_, a)| *a == "--output-partial-info-plist") {
        let Some(p) = argv.get(j + 1) else { return crash("list index out of range") };
        let _ = a;
        let w = || -> std::io::Result<()> {
            if let Some(d) = absolute(p).parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(p, super::pyplist::xml(&super::pyplist::V::Dict(vec![])).unwrap())
        };
        w().map_err(|e| Fail::Crash(oserror(&e, p)))?;
    }
    Ok(())
}

/// `x86sim tool ibtool ARGS`
pub fn run(args: Vec<std::ffi::OsString>) -> anyhow::Result<i32> {
    Ok(main(&args.iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>()))
}

thread_local! {
    static LENIENT_SHAPE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn lenient_shape() -> bool {
    LENIENT_SHAPE.with(|c| c.get())
}

fn with_lenient_shape<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            LENIENT_SHAPE.with(|c| c.set(self.0));
        }
    }
    let prev = LENIENT_SHAPE.with(|c| c.replace(true));
    let _guard = Reset(prev);
    f()
}

fn is_cosmetic_shape_refusal(msg: &str) -> bool {
    msg.contains("has unsupported attribute(s)") || msg.contains("has unsupported subelement(s)")
}

/// ibtool's exit status
pub fn main(argv: &[String]) -> i32 {
    if argv.iter().any(|a| a == "--version") {
        print!("{VERSION_XML}");
        return 0;
    }
    let mut ctx = Ctx::default();
    let lookup = |flag: &str| argv[..argv.len().saturating_sub(1)].iter().position(|a| a == flag).map(|i| argv[i + 1].as_str());
    if let Some(m) = lookup("--module") {
        ctx.module = Some(swift_module(m, argv));
    }
    if let Some(t) = lookup("--minimum-deployment-target") {
        ctx.min_deploy = deployment_target(t);
    }
    let (mut action, mut action_out, mut positional): (Option<&str>, Option<&str>, Vec<&str>) = (None, None, vec![]);
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].as_str();
        if a == "--compile" || a == "--link" {
            action = Some(a);
            action_out = argv.get(i + 1).filter(|s| !s.starts_with('-')).map(String::as_str);
            i += if action_out.is_some() { 2 } else { 1 };
        } else if VALUE_FLAGS.contains(&a) {
            i += 2;
        } else if BARE_FLAGS.contains(&a) {
            i += 1;
        } else if a.ends_with(".storyboard")
            || a.ends_with(".xib")
            || a.ends_with(".storyboardc")
            || (action.is_some() && !a.starts_with('-'))
        {
            positional.push(a);
            i += 1;
        } else {
            eprintln!("error: ibtool: unknown argument {}", repr_str(a));
            // an option this compiler does not implement (--companion-strings-file: a localized storyboard's strings)
            return fallback(argv, "an option it does not handle").unwrap_or(2);
        }
    }
    let comp_dir = || argv.iter().position(|a| a == "--compilation-directory").map(|j| argv.get(j + 1));
    match action {
        None if !positional.is_empty() => {
            let dir = match comp_dir() {
                Some(Some(d)) if positional.len() == 1 && positional[0].ends_with(".storyboard") && !d.is_empty() => d,
                Some(None) if positional.len() == 1 && positional[0].ends_with(".storyboard") => {
                    return failed(argv, Fail::Crash("list index out of range".into()));
                }
                _ => {
                    eprintln!("error: ibtool: storyboard compile needs one .storyboard and --compilation-directory");
                    return 2;
                }
            };
            match compile_storyboard(&ctx, positional[0], dir).and_then(|sbc| partial_plists(argv).map(|_| sbc)) {
                Ok(sbc) => {
                    eprintln!("/* {sbc} */");
                    0
                }
                Err(e) => {
                    let retry_lenient = matches!(&e, Fail::Refuse(m) if is_cosmetic_shape_refusal(m))
                        && std::env::var("X86SIM_IBTOOL_STRICT").as_deref() != Ok("1");
                    let rc = failed(argv, e);
                    if rc != 0 && retry_lenient {
                        match with_lenient_shape(|| compile_storyboard(&ctx, positional[0], dir).and_then(|sbc| partial_plists(argv).map(|_| sbc))) {
                            Ok(sbc) => {
                                eprintln!("/* {sbc} */");
                                return 0;
                            }
                            Err(Fail::Refuse(m)) => eprintln!("error: ibtool: {m}"),
                            Err(Fail::Crash(m)) => eprintln!("ibtool: {m}"),
                        }
                    }
                    rc
                }
            }
        }
        Some("--compile") => {
            let (Some(out), [input]) = (action_out, positional.as_slice()) else {
                eprintln!("error: ibtool: --compile needs OUT.nib and IN.xib");
                return 2;
            };
            if input.ends_with(".storyboard") {
                let expected = Path::new(input)
                    .file_stem()
                    .map(|s| format!("{}.storyboardc", s.to_string_lossy()));
                let same_name = expected.as_deref() == Path::new(out).file_name().and_then(|s| s.to_str());
                let dir = Path::new(out)
                    .parent()
                    .and_then(|p| p.to_str())
                    .filter(|p| !p.is_empty())
                    .unwrap_or(".");
                let compile_once = || {
                    if !same_name {
                        refuse!(
                            "--compile storyboard output {out} does not match {}",
                            expected.as_deref().unwrap_or("*.storyboardc")
                        );
                    }
                    compile_storyboard(&ctx, input, dir).and_then(|sbc| partial_plists(argv).map(|_| sbc))
                };
                return match compile_once() {
                    Ok(sbc) => {
                        eprintln!("/* {sbc} */");
                        0
                    }
                    Err(e) => {
                        let retry_lenient = matches!(&e, Fail::Refuse(m) if is_cosmetic_shape_refusal(m))
                            && std::env::var("X86SIM_IBTOOL_STRICT").as_deref() != Ok("1");
                        let rc = failed(argv, e);
                        if rc != 0 && retry_lenient {
                            match with_lenient_shape(compile_once) {
                                Ok(sbc) => {
                                    eprintln!("/* {sbc} */");
                                    return 0;
                                }
                                Err(Fail::Refuse(m)) => eprintln!("error: ibtool: {m}"),
                                Err(Fail::Crash(m)) => eprintln!("ibtool: {m}"),
                            }
                        }
                        rc
                    }
                };
            }
            let xib = *input;
            let compile_once = || {
                compile_xib(&ctx, xib).and_then(|data| {
                    partial_plists(argv)?;
                    let tmp = format!("{out}.tmp-nibarchive");
                    std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, out)).map_err(|e| Fail::Crash(oserror(&e, &tmp)))
                })
            };
            match compile_once() {
                Ok(()) => 0,
                Err(e) => {
                    let retry_lenient = matches!(&e, Fail::Refuse(m) if is_cosmetic_shape_refusal(m))
                        && std::env::var("X86SIM_IBTOOL_STRICT").as_deref() != Ok("1");
                    let rc = failed(argv, e);
                    if rc != 0 && retry_lenient {
                        match with_lenient_shape(compile_once) {
                            Ok(()) => return 0,
                            Err(Fail::Refuse(m)) => eprintln!("error: ibtool: {m}"),
                            Err(Fail::Crash(m)) => eprintln!("ibtool: {m}"),
                        }
                    }
                    rc
                }
            }
        }
        Some(_) => {
            let Some(out) = action_out else {
                eprintln!("error: ibtool: --link needs OUT and at least one .storyboardc");
                return 2;
            };
            if positional.is_empty() {
                eprintln!("error: ibtool: --link needs OUT and at least one .storyboardc");
                return 2;
            }
            let sources: Vec<String> = positional.iter().map(|s| (*s).to_string()).collect();
            match link_storyboards(out, &sources) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("error: ibtool: {}", oserror(&e, &sources[0]));
                    1
                }
            }
        }
        None => {
            eprintln!("error: ibtool: no action given (expected --compile, --link, a .storyboard input, or --version)");
            2
        }
    }
}

#[cfg(test)]
mod tests;
