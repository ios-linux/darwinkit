//! macOS (targetRuntime MacOSX.Cocoa) xibs as Apple's ibtool 27.0 compiles them: the classic keyed NSIBObjectData graph
//! (NSRoot = File's Owner, NSConnections, NSObjectsKeys/Values in document pre-order, NSOidsKeys/Values 1..n, the
//! accessibility connectors) in the NIBArchive container of iOS nibs, without its LNE trailer. Object creation order is
//! Apple's: visible windows with their whole content tree, then every connection in source-id order building its
//! destination on first reference, then the document walk. Every rule is an oracle probe (tests/dev/fixtures/ibtool/
//! golden-mac and the NetNewsWire corpus); a document outside them fails, with no fallback (exit 1, as the original).
mod table;
mod view;

use super::nib::Val;
use super::{swift_class, Ctx, Fail, B, R};
use crate::dev::py;
use crate::dev::xmltree::El;
use std::collections::HashMap;

/// An object, or a forward reference (LATE + n) filled before the archive is written
type Id = usize;
const LATE: Id = 1 << 40;

macro_rules! fail {
    ($($t:tt)*) => { return Err($crate::dev::ib::Fail::Crash(format!($($t)*))) };
}
use fail;

fn no<T>(what: impl std::fmt::Display) -> R<T> {
    Err(Fail::Crash(what.to_string()))
}

const GRAY22_ICC: &[u8] = include_bytes!("gray22.icc");
const SRGB_ICC: &[u8] = include_bytes!("srgb.icc");

/// System catalog colors: (name, NSWhite or NSRGB payload, NSComponents). 4-component NSComponents are encoded in sRGB; 2-component in Generic Gray Gamma 2.2.
const CATALOG_COLORS: &[(&str, &[u8], &[u8])] = &[
    ("controlColor", b"0.602715373\0", b"0.6666666667 1"),
    ("labelColor", b"0\0", b"0 1"),
    ("secondaryLabelColor", b"0.2637968361\0", b"0.3333333333 1"),
    ("tertiaryLabelColor", b"0.4375036359\0", b"0.4666666667 1"),
    ("quaternaryLabelColor", b"0.6477062404\0", b"0.6 1"),
    ("textColor", b"0\0", b"0 1"),
    ("placeholderTextColor", b"0.6477062404\0", b"0.6 1"),
    ("selectedTextColor", b"0\0", b"0 1"),
    ("textBackgroundColor", b"1\0", b"1 1"),
    ("selectedTextBackgroundColor", b"0.602715373\0", b"0.6666666667 1"),
    ("keyboardFocusIndicatorColor", b"0.213\0", b"0.213 1"),
    ("controlAccentColor", b"0.352941 0.666667 0.913725\0", b"0.352941 0.666667 0.913725 1"),
    ("controlTextColor", b"0\0", b"0 1"),
    ("disabledControlTextColor", b"0.4375036359\0", b"0.4666666667 1"),
    ("controlBackgroundColor", b"0.602715373\0", b"0.6666666667 1"),
    ("_sourceListBackgroundColor", b"0.602715373\0", b"0.6666666667 1"),
    ("selectedControlTextColor", b"0\0", b"0 1"),
    ("windowBackgroundColor", b"0.9493610263\0", b"0.9493610263 1"),
    ("windowFrameTextColor", b"0\0", b"0 1"),
    ("underPageBackgroundColor", b"0.8\0", b"0.8 1"),
    ("findHighlightColor", b"1 0.9 0.35\0", b"1 0.9 0.35 1"),
    ("unemphasizedSelectedTextBackgroundColor", b"0.9015956522\0", b"0.9015956522 1"),
    ("alternatingEvenBackgroundColor", b"1\0", b"1 1"),
    ("alternatingOddBackgroundColor", b"0.9658410256\0", b"0.9658410256 1"),
    ("linkColor", b"0.039216 0.423529 0.815686\0", b"0.039216 0.423529 0.815686 1"),
    ("separatorColor", b"0.874618\0", b"0.874618 1"),
    ("gridColor", b"0.4246723652\0", b"0.5 1"),
    ("headerTextColor", b"0\0", b"0 1"),
    ("headerColor", b"1\0", b"1 1"),
    ("highlightColor", b"0.733333 0.827451 0.898039\0", b"0.733333 0.827451 0.898039 1"),
    ("selectedMenuItemTextColor", b"1\0", b"1 1"),
    ("selectedContentBackgroundColor", b"0.258824 0.513725 0.870588\0", b"0.258824 0.513725 0.870588 1"),
    ("unemphasizedSelectedContentBackgroundColor", b"0.9015956522\0", b"0.9015956522 1"),
];

/// colorSpace="custom" colors (white, red, green, blue, alpha as written) -> ColorSync's display conversion (NSRGB /
/// NSWhite), its space and NSLinearExposure; only the corpus colors are probed
type Custom = ([Option<&'static str>; 5], &'static [u8], bool, &'static [u8]);
const CUSTOM_COLORS: [Custom; 4] = [
    ([None, Some("1"), Some("1"), Some("1"), Some("0.0")], b"1 1 1 0\0", false, b"1"),
    ([Some("0.0"), None, None, None, Some("0.0")], b"0 0\0", true, b"1"),
    ([None, Some("0.030999999493360519"), Some("0.41600000858306885"), Some("0.93300002813339233"), Some("1")], b"0.0493131876 0.3120345175 0.9147195816\0", false, b"0"),
    ([None, Some("1"), Some("0"), Some("0"), Some("1")], b"0.9859541655 0 0.02694000863\0", false, b"1"),
];

/// metaFont -> (NSSize, NSfFlags, NSName)
const META_FONTS: [(&str, f64, i64, &str); 15] = [
    ("system", 13.0, 1044, ".AppleSystemUIFont"),
    ("smallSystem", 11.0, 3100, ".AppleSystemUIFont"),
    ("miniSystem", 9.0, 3100, ".AppleSystemUIFont"),
    ("boldSystem", 13.0, 2072, ".AppleSystemUIFontBold"),
    ("smallBoldSystem", 11.0, 6204, ".AppleSystemUIFontBold"),
    ("smallSystemBold", 11.0, 3357, ".AppleSystemUIFontBold"),
    ("label", 10.0, 3100, ".AppleSystemUIFont"),
    ("toolTips", 11.0, 3100, ".AppleSystemUIFont"),
    ("menu", 13.0, 1558, ".AppleSystemUIFont"),
    ("message", 13.0, 1558, ".AppleSystemUIFont"),
    ("palette", 11.0, 3100, ".AppleSystemUIFont"),
    ("titleBar", 13.0, 1044, ".AppleSystemUIFont"),
    ("systemDetail", 11.0, 3100, ".AppleSystemUIFont"),
    ("cellTitle", 12.0, 4883, ".AppleSystemUIFont"),
    ("systemBold", 13.0, 2072, ".AppleSystemUIFontBold"),
];

/// textStyle -> (NSSize, UICTFontTextStyle usage, bold)
const TEXT_STYLES: [(&str, f64, &str, bool); 4] =
    [("callout", 12.0, "Callout", false), ("headline", 13.0, "Headline", true), ("subheadline", 11.0, "Subhead", false), ("title3", 15.0, "Title3", false)];

fn look<T: Copy>(t: &[(&str, T)], k: Option<&str>) -> Option<T> {
    k.and_then(|k| super::xib::get(t, k))
}

/// One (object, parent) row of NSObjectsKeys/Values, or a table's rows, made after the connections (prototype cells
/// build lazily)
#[derive(Clone)]
enum Pr<'a> {
    P(Id, Option<Id>),
    Table(&'a El),
}

/// A grid's rows, columns and gridCell id -> cell
type Grid = (Vec<Id>, Vec<Id>, HashMap<String, Id>);

/// Layout guides by id (made on first reference) and the kinds a view declares
type Guides = HashMap<String, Id>;

/// An id_map key: the id, or (no id attribute) a key no XML attribute can hold
fn key(id: Option<&str>) -> String {
    id.unwrap_or("\u{1}").to_string()
}

fn cell_key(id: Option<&str>) -> R<String> {
    id.map(|i| format!("{i}#cell")).map_or_else(|| no("a control without an id"), Ok)
}

// ------------------------------------------------------------------------------------------------- numbers and text

/// float() of an attribute: a missing or malformed value fails
fn num(v: Option<&str>) -> R<f64> {
    v.and_then(py::float).map_or_else(|| no(format!("not a number: {v:?}")), Ok)
}

fn num_or(v: Option<&str>, d: f64) -> R<f64> {
    v.map_or(Ok(d), |s| num(Some(s)))
}

fn int(v: Option<&str>) -> R<i64> {
    v.and_then(py::int).map_or_else(|| no(format!("not an integer: {v:?}")), Ok)
}

/// A geometry number as Apple writes it: whole values without a fraction, else %g
fn g(v: f64) -> R<String> {
    if !v.is_finite() {
        fail!("{v} is not a size");
    }
    Ok(if v == v.trunc() && v.abs() < 1e15 { format!("{}", v as i64) } else { py::fmt_g(v, 6) })
}

fn gs(v: Option<&str>) -> R<String> {
    g(num(v)?)
}

/// `{a, b}` with defaults for missing or empty values (hugging / compression priority strings)
fn pair(a: Option<&str>, da: f64, b: Option<&str>, db: f64) -> R<String> {
    let v = |s: Option<&str>, d: f64| num_or(s.filter(|s| !s.is_empty()), d).and_then(g);
    Ok(format!("{{{}, {}}}", v(a, da)?, v(b, db)?))
}

/// The f32 a value is stored as; one beyond f32's range fails (struct.pack)
fn f32v(v: f64) -> R<f64> {
    let f = v as f32;
    if f.is_infinite() && v.is_finite() {
        fail!("{v} does not fit a float");
    }
    Ok(f as f64)
}

/// The smallest signed width; negatives as int64
fn fit(v: i64) -> Val {
    match v {
        v if v < 0 => Val::I64(v),
        0..128 => Val::I8(v),
        128..32768 => Val::I16(v),
        32768..0x8000_0000 => Val::I32(v),
        _ => Val::I64(v),
    }
}

fn fit32(v: i64) -> Val {
    match v {
        -128..128 => Val::I8(v),
        -32768..32768 => Val::I16(v),
        _ => Val::I32(v),
    }
}

/// A 32-bit flags word as a signed int
fn i32s(v: i64) -> i64 {
    if v > 0x7FFF_FFFF {
        v - 0x1_0000_0000
    } else {
        v
    }
}

/// `{{x, y}, {w, h}}` of a <rect>
fn rect_str(r: &El) -> R<String> {
    Ok(format!("{{{{{}, {}}}, {{{}, {}}}}}", g(num_or(r.get("x"), 0.0)?)?, g(num_or(r.get("y"), 0.0)?)?, gs(r.get("width"))?, gs(r.get("height"))?))
}

fn frame_rect(el: &El, key: &str) -> R<String> {
    let Some(r) = el.find(&format!("rect[@key='{key}']")) else { fail!("<{}> without rect {key}", el.tag) };
    rect_str(r)
}

fn size_str(el: &El) -> R<String> {
    let Some(r) = el.find("rect[@key='frame']") else { fail!("<{}> without a frame rect", el.tag) };
    Ok(format!("{{{}, {}}}", gs(r.get("width"))?, gs(r.get("height"))?))
}

fn translates(el: &El) -> bool {
    el.get("translatesAutoresizingMaskIntoConstraints") == Some("NO") && el.get("fixedFrame") != Some("YES")
}

/// NSvFlags: 256 | autoresizing bits (268 when constraints place the view); hidden sets the sign bit (int64)
fn vflags(el: &El) -> i64 {
    let mut v = 256;
    if translates(el) {
        v = 268;
    } else if let Some(m) = el.find("autoresizingMask[@key='autoresizingMask']") {
        v |= super::xib::RESIZE_FLAGS.iter().filter(|(f, _)| m.get(f) == Some("YES")).fold(0, |a, (_, b)| a | b);
    }
    if el.get("hidden") == Some("YES") {
        v - 0x8000_0000
    } else {
        v
    }
}

fn vval(v: i64) -> Val {
    if v < 0 {
        Val::I64(v)
    } else {
        Val::I16(v)
    }
}

/// An ElementTree `[@a='v']` value: a quote in it is a syntax error, a missing one reads "None"
fn pred(v: Option<&str>) -> R<&str> {
    match v {
        Some(s) if s.contains('\'') => no("a quote in an id"),
        Some(s) => Ok(s),
        None => Ok("None"),
    }
}

/// `.//*[@id='X']` under `root`
fn find_id<'e>(root: &'e El, id: Option<&str>) -> R<Option<&'e El>> {
    let id = pred(id)?;
    Ok(root.iter().into_iter().skip(1).find(|e| e.get("id") == Some(id)))
}

/// Python's binascii.a2b_base64 without strict mode: non-alphabet characters and pads are skipped; a final partial
/// group must be completed by pads after its last character
fn b64(s: &str) -> R<Vec<u8>> {
    if !s.is_ascii() {
        fail!("non-ASCII base64");
    }
    let (mut out, mut quad, mut left, mut pads) = (vec![], 0, 0u32, 0);
    for c in s.bytes() {
        if c == b'=' {
            pads += 1;
            continue;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        } as u32;
        pads = 0;
        match quad {
            0 => {}
            1 => out.push(((left << 2) | (v >> 4)) as u8),
            2 => out.push((((left & 0xf) << 4) | (v >> 2)) as u8),
            _ => out.push((((left & 3) << 6) | v) as u8),
        }
        left = v;
        quad = (quad + 1) % 4;
    }
    if quad == 1 || (quad > 1 && quad + pads < 4) {
        fail!("incorrect base64 padding");
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------- builder

/// The object graph of one nib: R7-d's builder (objects, the string pool) plus the macOS pools and the document state
#[derive(Default)]
struct M<'a> {
    b: B<'a>,
    localize: bool,
    /// an embedded prototype-cell nib
    proto: bool,
    ids: HashMap<String, Id>,
    lates: Vec<Option<Id>>,
    pool: HashMap<String, Id>,
    /// view id -> its constraint ids in Apple's order
    cons_order: HashMap<String, Vec<Option<&'a str>>>,
    /// gridView id -> (rows, columns, gridCell id -> cell)
    grids: HashMap<String, Grid>,
    images: HashMap<&'a str, &'a El>,
    named: HashMap<&'a str, Option<&'a El>>,
    /// the window content view's canvas frame and its window's contentRect size, while the content builds
    cv_rect: Option<&'a El>,
    cv_content: Option<(f64, f64)>,
}

impl M<'_> {
    fn new(ctx: &Ctx, localize: bool, proto: bool) -> Self {
        M { b: B::new(ctx), localize, proto, ..Default::default() }
    }

    fn o(&mut self, cls: &'static str) -> Id {
        self.b.new_obj(cls)
    }

    fn v(&mut self, o: Id, k: &str, v: Val) {
        self.b.add(o, k, v)
    }

    fn r(&mut self, o: Id, k: &str, t: Id) {
        self.v(o, k, Val::Ref(t))
    }

    fn nr(&mut self, o: Id, k: &str, t: Option<Id>) {
        self.v(o, k, t.map_or(Val::Nil, Val::Ref))
    }

    fn nil(&mut self, o: Id, k: &str) {
        self.v(o, k, Val::Nil)
    }

    fn t(&mut self, o: Id, k: &str, v: bool) {
        self.v(o, k, if v { Val::True } else { Val::False })
    }

    fn i8(&mut self, o: Id, k: &str, v: i64) {
        self.v(o, k, Val::I8(v))
    }

    fn f(&mut self, o: Id, k: &str, v: f64) {
        self.v(o, k, Val::F64(v))
    }

    fn s(&mut self, o: Id, k: &str, text: &str) {
        let s = self.b.string(text);
        self.r(o, k, s)
    }

    /// A string value from an attribute that must be there
    fn so(&mut self, o: Id, k: &str, text: Option<&str>) -> R<()> {
        let Some(t) = text else { fail!("{k} without a value") };
        self.s(o, k, t);
        Ok(())
    }

    fn arr(&mut self, cls: &'static str) -> Id {
        let a = self.o(cls);
        self.t(a, "NSInlinedValue", false);
        a
    }

    fn push(&mut self, a: Id, t: Id) {
        self.r(a, "UINibEncoderEmptyKey", t)
    }

    fn push_s(&mut self, a: Id, text: &str) {
        self.s(a, "UINibEncoderEmptyKey", text)
    }

    fn late(&mut self) -> Id {
        self.lates.push(None);
        LATE + self.lates.len() - 1
    }

    fn fill(&mut self, late: Id, to: Id) {
        self.lates[late - LATE] = Some(to);
    }

    fn get(&self, id: Option<&str>) -> Option<Id> {
        self.ids.get(&key(id)).copied()
    }

    fn at(&self, id: Option<&str>) -> R<Id> {
        self.get(id).map_or_else(|| no(format!("{id:?} is not built")), Ok)
    }

    fn set(&mut self, id: Option<&str>, o: Id) {
        self.ids.insert(key(id), o);
    }

    /// The pooled object for KEY (None: never pooled), made by MAKE on first use
    fn pooled(&mut self, k: Option<String>, make: impl FnOnce(&mut Self) -> R<Id>) -> R<Id> {
        if let Some(&o) = k.as_ref().and_then(|k| self.pool.get(k)) {
            return Ok(o);
        }
        let o = make(self)?;
        if let Some(k) = k {
            self.pool.insert(k, o);
        }
        Ok(o)
    }

    /// The archive's IBNSSafeAreaLayoutGuide / IBNSLayoutMarginsGuide / IBNSClipsToBounds tail of a view
    fn ib_tail(&mut self, o: Id) {
        self.nil(o, "IBNSSafeAreaLayoutGuide");
        self.nil(o, "IBNSLayoutMarginsGuide");
        self.i8(o, "IBNSClipsToBounds", 0);
    }

    /// A view's head: responder, touch bar, NSvFlags
    fn head(&mut self, o: Id, el: &El, sup: Option<Id>) {
        self.nr(o, "NSNextResponder", sup);
        self.nil(o, "NSNibTouchBar");
        self.v(o, "NSvFlags", vval(vflags(el)));
    }

    /// An NSNumber, pooled across the archive by numeric value
    fn number(&mut self, v: Val) -> Id {
        let x = match v {
            Val::I8(i) | Val::I16(i) | Val::I32(i) | Val::I64(i) => i as f64,
            Val::F64(f) => f,
            _ => unreachable!(),
        };
        let k = (!x.is_nan()).then(|| format!("num:{}", (x + 0.0).to_bits()));
        self.pooled(k, |m| {
            let o = m.o("NSNumber");
            m.v(o, if matches!(v, Val::F64(_)) { "NS.dblval" } else { "NS.intval" }, v);
            Ok(o)
        })
        .unwrap()
    }

    /// A user string: NSLocalizableString (keyed OWNER+SUFFIX) in an .lproj output, else the pooled string
    fn loc(&mut self, owner: Option<&str>, text: Option<&str>, suffix: &str) -> R<Id> {
        let Some(text) = text else { fail!("a missing string") };
        if text.is_empty() || !self.localize {
            return Ok(self.b.string(text));
        }
        let Some(owner) = owner else { fail!("a localized string without an id") };
        let o = self.o("NSLocalizableString");
        self.v(o, "NS.bytes", Val::Data(text.as_bytes().to_vec()));
        self.s(o, "NSKey", &format!("{owner}{suffix}"));
        self.s(o, "NSDev", text);
        Ok(o)
    }

    fn title(&mut self, owner: Option<&str>, text: Option<&str>) -> R<Id> {
        self.loc(owner, text, ".title")
    }

    // ------------------------------------------------------------------------------------------------- fonts

    fn font(&mut self, fd: &El, appearance_key: bool) -> R<Id> {
        if let Some(ts) = fd.get("textStyle") {
            return self.pooled(Some(format!("font:style:{ts}")), |m| {
                let Some((_, size, usage, bold)) = TEXT_STYLES.iter().find(|t| t.0 == ts) else { fail!("textStyle {ts} not probed") };
                let o = m.o("NSFont");
                m.s(o, "NSName", if *bold { ".AppleSystemUIFontBold" } else { ".AppleSystemUIFont" });
                m.f(o, "NSSize", *size);
                m.v(o, "NSfFlags", fit(16));
                let d = m.style_descriptor(usage, *size);
                m.r(o, "NSTextStyleDescriptor", d);
                m.t(o, "NSHasWidth", true);
                Ok(o)
            });
        }
        if fd.get("usesAppearanceFont") == Some("YES") {
            return self.pooled(Some(format!("font:appearance:{appearance_key}")), |m| {
                let o = m.o("NSFont");
                m.s(o, "NSName", ".AppleSystemUIFont");
                if appearance_key {
                    m.t(o, "NSFontUsesAppearanceFontSize", false);
                }
                m.f(o, "NSSize", 13.0);
                m.v(o, "NSfFlags", fit(1044));
                Ok(o)
            });
        }
        if let (Some(name), None) = (fd.get("name"), fd.get("metaFont")) {
            return self.pooled(Some(format!("font:name:{name}|{:?}", fd.get("size"))), |m| {
                let o = m.o("NSFont");
                m.s(o, "NSName", name);
                let size = num_or(fd.get("size"), 13.0)?;
                m.f(o, "NSSize", size);
                m.v(o, "NSfFlags", fit(16));
                Ok(o)
            });
        }
        let Some(meta) = fd.get("metaFont") else { fail!("<font> without metaFont") };
        let Some(&(_, mut size, flags, name)) = META_FONTS.iter().find(|f| f.0 == meta) else { fail!("metaFont {meta} not probed") };
        if fd.get("size").is_some_and(|s| !s.is_empty()) {
            size = num(fd.get("size"))?;
        }
        self.pooled((!size.is_nan()).then(|| format!("font:meta:{meta}|{}", (size + 0.0).to_bits())), |m| Ok(m.plain_font(name, size, flags)))
    }

    fn plain_font(&mut self, name: &str, size: f64, flags: i64) -> Id {
        let o = self.o("NSFont");
        self.s(o, "NSName", name);
        self.f(o, "NSSize", size);
        self.v(o, "NSfFlags", fit(flags));
        o
    }

    /// The plain .AppleSystemUIFont of a font-less cell
    fn system_font(&mut self, size: f64, flags: i64) -> Id {
        self.pooled(Some(format!("font:plain:{size}|{flags}")), |m| Ok(m.plain_font(".AppleSystemUIFont", size, flags))).unwrap()
    }

    fn style_descriptor(&mut self, usage: &str, size: f64) -> Id {
        self.pooled(Some(format!("font:desc:{usage}")), |m| {
            let o = m.o("NSFontDescriptor");
            let a = m.arr("NSDictionary");
            m.push_s(a, "NSCTFontSizeCategoryAttribute");
            let n = m.number(Val::I8(3));
            m.push(a, n);
            m.push_s(a, "NSCTFontUIUsageAttribute");
            m.push_s(a, &format!("UICTFontTextStyle{usage}"));
            m.push_s(a, "NSFontSizeAttribute");
            let n = m.number(Val::F64(size));
            m.push(a, n);
            m.r(o, "NSFontDescriptorAttributes", a);
            m.v(o, "NSFontDescriptorOptions", Val::I64(2147517444));
            Ok(o)
        })
        .unwrap()
    }

    // ------------------------------------------------------------------------------------------------ colors

    fn space(&mut self, srgb: bool) -> Id {
        self.pooled(Some(format!("space:{srgb}")), |m| {
            let cs = m.o("NSColorSpace");
            if srgb {
                m.i8(cs, "NSID", 7);
            } else {
                m.i8(cs, "NSID", 9);
                m.i8(cs, "NSModel", 0);
            }
            let d = m.o("NSData");
            m.v(d, "NS.bytes", Val::Data(if srgb { SRGB_ICC } else { GRAY22_ICC }.to_vec()));
            m.r(cs, "NSICC", d);
            Ok(cs)
        })
        .unwrap()
    }

    /// A color in a custom space: NSWhite (gray) or NSRGB (sRGB) payload, the components, the exposure
    fn spaced(&mut self, gray: bool, payload: &[u8], comps: &[u8], exposure: &[u8]) -> Id {
        let o = self.o("NSColor");
        self.i8(o, "NSColorSpace", if gray { 3 } else { 1 });
        self.v(o, if gray { "NSWhite" } else { "NSRGB" }, Val::Data(payload.to_vec()));
        let cs = self.space(!gray);
        self.r(o, "NSCustomColorSpace", cs);
        self.v(o, "NSComponents", Val::Data(comps.to_vec()));
        self.v(o, "NSLinearExposure", Val::Data(exposure.to_vec()));
        o
    }

    fn custom_color(&mut self, el: &El) -> R<Id> {
        let gray = el.has("white");
        let attrs = ["white", "red", "green", "blue", "alpha"].map(|k| el.get(k));
        let keys: &[&str] = if gray { &["white", "alpha"] } else { &["red", "green", "blue", "alpha"] };
        let comps = keys.iter().map(|k| num(Some(el.get(k).unwrap_or("1"))).map(|v| py::fmt_g(v, 10))).collect::<R<Vec<_>>>()?.join(" ");
        let Some((_, payload, space_gray, exposure)) = CUSTOM_COLORS.iter().find(|c| c.0 == attrs && c.2 == gray) else { fail!("custom color {attrs:?} not probed") };
        self.pooled(Some(format!("custom:{payload:?}|{space_gray}")), |m| Ok(m.spaced(*space_gray, payload, comps.as_bytes(), exposure)))
    }

    /// A catalog wrapper (NSColorSpace 6) around INNER, made after the wrapper unless `inner_first`
    fn wrapper(&mut self, catalog: &str, name: &str, inner: impl FnOnce(&mut Self) -> R<Id>, inner_first: bool) -> R<Id> {
        let head = |m: &mut Self| {
            let o = m.o("NSColor");
            m.i8(o, "NSColorSpace", 6);
            m.s(o, "NSCatalogName", catalog);
            m.s(o, "NSColorName", name);
            o
        };
        let (o, i) = if inner_first {
            let i = inner(self)?;
            (head(self), i)
        } else {
            let o = head(self);
            (o, inner(self)?)
        };
        self.r(o, "NSColor", i);
        Ok(o)
    }

    fn catalog_color(&mut self, catalog: Option<&str>, name: Option<&str>) -> R<Id> {
        if catalog != Some("System") {
            fail!("color catalog {catalog:?} not probed");
        }
        let Some(name) = name else { fail!("a System color without a name") };
        let raw = |m: &mut Self, rgb: &'static [u8], comps: &'static [u8], k: &str| m.pooled(Some(k.into()), |m| Ok(m.spaced(false, rgb, comps, b"1")));
        let blue = move |m: &mut Self| raw(m, b"0 0 0.9981992245\0", b"0 0 1 1", "blue");
        self.pooled(Some(format!("cat:{name}")), |m| match name {
            "linkColor" | "systemBlueColor" => m.wrapper("System", name, blue, false),
            "textInsertionPointColor" => m.wrapper("System", name, |m| m.catalog_color(Some("System"), Some("systemBlueColor")), false),
            "systemRedColor" => m.wrapper("System", name, |m| raw(m, b"0.9859541655 0 0.02694000863\0", b"1 0 0 1", "red"), false),
            // its inner color is the controlBackgroundColor wrapper, made first
            "_sourceListBackgroundColor" => m.wrapper("System", name, |m| m.catalog_color(Some("System"), Some("controlBackgroundColor")), true),
            // the gridColor wrapper (separator's own values never archive)
            "separatorColor" => m.wrapper("System", name, |m| m.catalog_color(Some("System"), Some("gridColor")), false),
            _ => {
                let Some(&(_, payload, comps)) = CATALOG_COLORS.iter().find(|c| c.0 == name) else { fail!("System color {name} not probed") };
                let is_gray = comps.split(|&b| b == b' ').count() == 2;
                let tag = if is_gray { "white" } else { "rgb" };
                m.wrapper("System", name, |m| m.pooled(Some(format!("{tag}:{payload:?}|{comps:?}")), |m| Ok(m.spaced(is_gray, payload, comps, b"1"))), false)
            }
        })
    }

    /// A <namedColor> asset: the '#$assets-mainBundleID' wrapper around its inline color
    fn named_color(&mut self, name: &str) -> R<Id> {
        self.pooled(Some(format!("named:{name}")), |m| {
            let Some(Some(el)) = m.named.get(name).copied() else { fail!("namedColor {name} not declared in <resources>") };
            m.wrapper("#$assets-mainBundleID", name, |m| m.custom_color(el), false)
        })
    }

    fn color(&mut self, c: Option<&El>) -> R<Id> {
        let Some(c) = c else { fail!("missing color") };
        if c.get("colorSpace") == Some("custom") {
            return self.custom_color(c);
        }
        self.catalog_color(c.get("catalog"), c.get("name"))
    }

    // ---------------------------------------------------------------------------------------- images, cursors

    fn design_size(&mut self, o: Id, size: Option<&str>) {
        match size {
            Some(s) => {
                let v = self.o("NSValue");
                self.i8(v, "NS.special", 2);
                self.s(v, "NS.sizeval", s);
                self.r(o, "IBDesignSize", v);
            }
            None => self.nil(o, "IBDesignSize"),
        }
        self.nil(o, "IBDesignImageConfiguration");
    }

    /// NSCustomResource for an <image name=...>: system names (NS*, catalog="system") carry the system namespace
    fn image(&mut self, name: &str) -> R<Id> {
        let decl = self.images.get(name).copied();
        let catalog = decl.is_some_and(|e| e.get("catalog") == Some("system"));
        let system = name.starts_with("NS") || catalog;
        self.pooled(Some(format!("img:{name}|{system}")), |m| {
            let o = m.o("NSCustomResource");
            m.s(o, "NSClassName", "NSImage");
            m.s(o, "NSResourceName", name);
            if catalog {
                m.s(o, "NSCatalogName", "system");
            }
            if system {
                m.s(o, "IBNamespaceID", "system");
            } else {
                m.nil(o, "IBNamespaceID");
            }
            let declared = decl.map(|e| format!("{{{}, {}}}", e.get("width").unwrap_or("0"), e.get("height").unwrap_or("0")));
            // template images archive their intrinsic size, catalog symbols 32 x 32
            let intrinsic = match name {
                "NSActionTemplate" => Some("{19, 19}"),
                "NSRemoveTemplate" => Some("{18, 4}"),
                "NSAddTemplate" => Some("{18, 16}"),
                _ if catalog => Some("{32, 32}"),
                _ => None,
            };
            m.design_size(o, intrinsic.or(declared.as_deref()));
            Ok(o)
        })
    }

    /// The menu state images (NSMenuCheckmark, NSMenuMixedState)
    fn menu_image(&mut self, name: &str, size: &str) -> Id {
        self.pooled(Some(format!("cimg:{name}|{size}")), |m| {
            let o = m.o("NSCustomResource");
            m.s(o, "NSClassName", "NSImage");
            m.s(o, "NSResourceName", name);
            m.nil(o, "IBNamespaceID");
            m.design_size(o, Some(size));
            Ok(o)
        })
        .unwrap()
    }

    fn cursor(&mut self, hotspot: &str, kind: i64) -> Id {
        self.pooled(Some(format!("cursor:{hotspot}|{kind}")), |m| {
            let o = m.o("NSCursor");
            m.s(o, "NSHotSpot", hotspot);
            m.v(o, "NSCursorType", fit(kind));
            Ok(o)
        })
        .unwrap()
    }

    // ------------------------------------------------------------------------------------------ class objects

    fn classref(&mut self, cls: Option<&str>, module: Option<&str>, provider: Option<&str>) -> R<Id> {
        let target = self.b.ctx.module.clone().filter(|m| !m.is_empty() && provider == Some("target"));
        let module = target.as_deref().or(module);
        let o = self.o("IBClassReference");
        self.so(o, "IBClassName", cls)?;
        match module.filter(|m| !m.is_empty()) {
            Some(m) => self.s(o, "IBModuleName", m),
            None => self.nil(o, "IBModuleName"),
        }
        match provider.filter(|p| !p.is_empty()) {
            Some(p) => self.s(o, "IBModuleProvider", p),
            None => self.nil(o, "IBModuleProvider"),
        }
        Ok(o)
    }

    fn custom_object(&mut self, el: &El, class: Option<&str>) -> R<Id> {
        let o = self.o("NSCustomObject");
        let c = self.classref(el.get("customClass").filter(|c| !c.is_empty()).or(class), el.get("customModule"), el.get("customModuleProvider"))?;
        self.r(o, "IBClassReference", c);
        self.so(o, "NSClassName", class)?;
        Ok(o)
    }

    fn swift_class(&self, el: &El) -> Option<String> {
        swift_class(&self.b.ctx, el)
    }

    /// NSClassName / NSOriginalClassName of a view with a custom class
    fn swapper_names(&mut self, o: Id, el: &El, original: &str) -> R<()> {
        let c = self.swift_class(el);
        self.so(o, "NSClassName", c.as_deref())?;
        self.s(o, "NSOriginalClassName", original);
        Ok(())
    }

    // ------------------------------------------------------------------------------------------------ archive

    /// The nib bytes: forward references filled (one never filled fails), keys in __NSSetM order, no trailer
    fn finish(mut self) -> R<Vec<u8>> {
        for o in &mut self.b.objs {
            for (_, v) in &mut o.values {
                if let Val::Ref(r) = v {
                    while *r >= LATE {
                        let Some(to) = self.lates[*r - LATE] else { fail!("a forward reference was never filled") };
                        *r = to;
                    }
                }
            }
        }
        super::nib::finalize(&self.b.objs, b"").map_err(Fail::Crash)
    }
}

// ---------------------------------------------------------------------------------------------------- document

/// The document's shared state while it compiles
struct Doc<'a> {
    objects: &'a El,
    owner: Id,
    conns: Id,
    conn_objs: Vec<Id>,
    /// (forward superview, parent xib id) filled after the connections
    late_pending: Vec<(Id, Option<&'a str>)>,
    /// (forward menu, parent menu xib id) filled after the tree walk
    late_menus: Vec<(Id, Option<&'a str>)>,
}

/// Compiles one macOS xib (the document ibtool parsed) to nib bytes
pub fn compile(ctx: &Ctx, doc: &El, path: &str) -> R<Vec<u8>> {
    let Some(objects) = doc.find("objects") else { fail!("{path}: no <objects> element") };
    // a stack view with arranged subviews was never archived (the original crashed on it)
    if objects.iter_tag("stackView").iter().any(|e| e.find("subviews").is_some_and(|s| !s.kids.is_empty())) {
        fail!("{path}: stack views with arranged subviews are not supported");
    }
    // xibs inside an .lproj are built by the localized-variant step: user strings become NSLocalizableString
    let mut m = M::new(ctx, path.contains(".lproj"), false);
    if let Some(res) = doc.find("resources") {
        for img in res.findall("image") {
            if let Some(n) = img.get("name") {
                m.images.insert(n, img);
            }
        }
        for nc in res.findall("namedColor") {
            if let Some(n) = nc.get("name") {
                m.named.insert(n, nc.find("color"));
            }
        }
    }
    let root = m.o("NSObject");
    let ibd = m.o("NSIBObjectData");
    m.r(root, "IB.objectdata", ibd);
    m.i8(root, "IB.systemFontUpdateVersion", 1);

    let top = |id: &str| objects.kids.iter().find(|e| e.get("id") == Some(id));
    let Some(owner_el) = top("-2") else { fail!("{path}: no File's Owner (id=-2)") };
    if owner_el.get("customClass").is_none_or(str::is_empty) {
        fail!("{path}: File's Owner without customClass");
    }
    let owner_cls = m.swift_class(owner_el);
    let owner = m.custom_object(owner_el, owner_cls.as_deref())?;
    m.set(Some("-2"), owner);

    // windows visible at launch first, their whole content trees inlined
    let vis = m.arr("NSMutableSet");
    let mut keys = vec![];
    let mut vis_ids = vec![];
    for w in objects.kids.iter().filter(|e| e.tag == "window" && e.get("visibleAtLaunch") != Some("NO")) {
        let o = m.o("NSWindowTemplate");
        m.push(vis, o);
        keys.extend(m.window(w, Some(owner), Some(o))?.1);
        vis_ids.push(w.get("id"));
    }
    let conns = m.arr("NSMutableArray");
    let mut d = Doc { objects, owner, conns, conn_objs: vec![], late_pending: vec![], late_menus: vec![] };
    let bind_keys = m.connections(&mut d)?;
    for (late, parent) in std::mem::take(&mut d.late_pending) {
        let p = m.at(parent)?;
        m.fill(late, p);
    }
    for el in &objects.kids {
        if !matches!(el.get("id"), Some("-1" | "-2" | "-3")) && el.tag != "placeholder" && m.get(el.get("id")).is_none() && el.tag != "menu" {
            fail!("top-level <{} id={:?}> is never referenced; Apple's build order unknown", el.tag, el.get("id"));
        }
    }

    let keys_arr = m.arr("NSArray");
    let Some(app_el) = top("-3") else { fail!("{path}: no Application object (id=-3)") };
    if app_el.get("customClass") != Some("NSObject") {
        fail!("{path}: Application customClass {:?} not probed", app_el.get("customClass"));
    }
    let nsapp = m.custom_object(app_el, Some("NSApplication"))?;
    // the document walk: NSObjectsKeys in document pre-order
    for el in &objects.kids {
        if matches!(el.get("id"), Some("-1" | "-2" | "-3")) || el.tag == "placeholder" || vis_ids.contains(&el.get("id")) {
            continue;
        }
        match el.tag.as_str() {
            "menu" => m.menu_keys(el, owner, &mut keys)?,
            // keyed once, from their bindings
            "userDefaultsController" => {}
            _ => m.collect(el, owner, &mut keys)?,
        }
    }
    keys.extend(bind_keys);
    for (late, menu) in std::mem::take(&mut d.late_menus) {
        let p = m.at(menu)?;
        m.fill(late, p);
    }
    let keys = m.expand(keys)?;
    m.push(keys_arr, nsapp);
    for &(o, _) in &keys {
        m.push(keys_arr, o);
    }
    let values_arr = m.arr("NSArray");
    m.push(values_arr, owner);
    for &(_, p) in &keys {
        m.push(values_arr, p);
    }
    let oids: Vec<Id> = [owner, nsapp].into_iter().chain(keys.iter().map(|k| k.0)).chain(d.conn_objs.iter().copied()).collect();
    let (oid_keys, oid_values) = m.oids(&oids);
    let (ax_conns, ax_oids, ax_vals) = m.accessibility(objects, oids.len())?;
    for (k, v) in [
        ("NSRoot", owner),
        ("NSVisibleWindows", vis),
        ("NSConnections", conns),
        ("NSObjectsKeys", keys_arr),
        ("NSObjectsValues", values_arr),
        ("NSOidsKeys", oid_keys),
        ("NSOidsValues", oid_values),
        ("NSAccessibilityConnectors", ax_conns),
        ("NSAccessibilityOidsKeys", ax_oids),
        ("NSAccessibilityOidsValues", ax_vals),
    ] {
        m.r(ibd, k, v);
    }
    m.finish()
}

impl<'a> M<'a> {
    /// Deferred table rows expanded: (object, parent) in order
    fn expand(&mut self, keys: Vec<Pr<'a>>) -> R<Vec<(Id, Id)>> {
        let mut out = vec![];
        for k in keys {
            match k {
                Pr::P(o, Some(p)) => out.push((o, p)),
                Pr::P(..) => fail!("an object without a parent"),
                Pr::Table(el) => out.extend(self.table_pairs(el)?),
            }
        }
        Ok(out)
    }

    /// NSOidsKeys / NSOidsValues (1..n as NSNumbers)
    fn oids(&mut self, oids: &[Id]) -> (Id, Id) {
        let keys = self.arr("NSArray");
        for &o in oids {
            self.push(keys, o);
        }
        let vals = self.arr("NSArray");
        for i in 1..=oids.len() {
            let n = self.number(fit(i as i64));
            self.push(vals, n);
        }
        (keys, vals)
    }

    /// <accessibility description=...> archives NSNibAXAttributeConnectors outside the main oid arrays (oids
    /// numbered after them)
    fn accessibility(&mut self, objects: &'a El, oid_count: usize) -> R<(Id, Id, Id)> {
        let conns = self.arr("NSMutableArray");
        let mut ax = vec![];
        for el in objects.iter() {
            let Some(a) = el.kids.iter().find(|k| k.tag == "accessibility" && k.has("description")) else { continue };
            let Some(dest) = self.get(el.get("id")) else { continue };
            let c = self.o("NSNibAXAttributeConnector");
            let t = self.o("NSMutableString");
            self.v(t, "NS.bytes", Val::Data(b"AXDescription".to_vec()));
            self.r(c, "AXDestinationArchiveKey", dest);
            self.r(c, "AXAttributeTypeArchiveKey", t);
            let v = self.loc(el.get("id"), a.get("description"), ".ibExternalAccessibilityDescription")?;
            self.r(c, "AXAttributeValueArchiveKey", v);
            ax.push(c);
            self.push(conns, c);
        }
        let oids = self.arr("NSArray");
        if ax.is_empty() {
            return Ok((conns, oids, oids));
        }
        let vals = self.arr("NSArray");
        for (i, &c) in ax.iter().enumerate() {
            self.push(oids, c);
            let n = self.number(fit((oid_count + 1 + i) as i64));
            self.push(vals, n);
        }
        Ok((conns, oids, vals))
    }

    /// Every connection in Apple's order: outlets, then actions, by source id ascending (ties in document order),
    /// then bindings by source id descending; returns the userDefaultsControllers' rows
    fn connections(&mut self, d: &mut Doc<'a>) -> R<Vec<Pr<'a>>> {
        let (mut outlets, mut actions, mut bindings) = (vec![], vec![], vec![]);
        for (src, c) in conn_blocks(d.objects) {
            match c.tag.as_str() {
                "binding" => bindings.push((src, c)),
                "action" => actions.push((src, c)),
                _ => outlets.push((src, c)),
            }
        }
        let id = |p: &(&El, &El)| p.0.get("id").unwrap_or("").to_string();
        outlets.sort_by_key(id);
        actions.sort_by_key(id);
        for (src, c) in outlets {
            self.outlet(d, src, c)?;
        }
        for (src, c) in actions {
            self.action(d, src, c)?;
        }
        bindings.sort_by_key(|p| std::cmp::Reverse(id(p)));
        let mut rows = vec![];
        for (src, c) in bindings {
            let (conn, row) = self.binding(d, src, c)?;
            rows.extend(row);
            self.push(d.conns, conn);
            d.conn_objs.push(conn);
        }
        Ok(rows)
    }

    fn outlet(&mut self, d: &mut Doc<'a>, src_el: &'a El, conn: &'a El) -> R<()> {
        let c = self.o("NSNibOutletConnector");
        let mut src = self.get(src_el.get("id"));
        if src.is_none() && src_el.tag == "tableCellView" {
            // a prototype cell view referenced by its own outlet before the tree walk builds it
            src = Some(self.build(src_el, None, &mut Guides::new(), None)?.0);
        }
        if src.is_none() && src_el.tag == "menu" {
            src = Some(self.menu(src_el)?);
        }
        let Some(src) = src else { fail!("connection source {:?} not built", src_el.get("id")) };
        self.r(c, "NSSource", src);
        let dest = conn.get("destination");
        if self.get(dest).is_none() {
            let Some(el) = find_id(d.objects, dest)? else { fail!("connection destination {dest:?} not found") };
            self.destination(d, el, dest)?;
        }
        let t = self.at(dest)?;
        self.r(c, "NSDestination", t);
        self.so(c, "NSLabel", conn.get("property"))?;
        self.nil(c, "NSChildControllerCreationSelectorName");
        self.push(d.conns, c);
        d.conn_objs.push(c);
        Ok(())
    }

    /// Builds a connection destination before the tree walk reaches it, in the order Apple's ibtool allocates
    fn destination(&mut self, d: &mut Doc<'a>, el: &'a El, dest: Option<&'a str>) -> R<()> {
        match el.tag.as_str() {
            "menu" => {
                self.menu(el)?;
            }
            "menuItem" => {
                let Some(parent) = menu_parent(d.objects, dest) else { fail!("menu item {dest:?} has no parent menu") };
                let late = self.late();
                self.menu_item(el, late)?;
                d.late_menus.push((late, parent.get("id")));
            }
            "customObject" => {
                let o = self.o("NSClassSwapper");
                let c = self.swift_class(el);
                self.so(o, "NSClassName", c.as_deref())?;
                self.s(o, "NSOriginalClassName", "NSObject");
                self.t(o, "NSInitializeWithInit", false);
                self.set(dest, o);
            }
            "constraint" => {
                // its items that are not built yet build right after it
                let mut lates = vec![];
                let owner = d.owner;
                let o = self.constraint(el, owner, &mut Guides::new(), &HashMap::new(), Some(&mut lates))?;
                self.set(dest, o);
                for (late, item) in lates {
                    let Some(item_el) = find_id(d.objects, item)? else { continue };
                    if self.get(item_el.get("id")).is_some() {
                        continue;
                    }
                    let sup = self.late();
                    self.build(item_el, Some(sup), &mut Guides::new(), Some(sup))?;
                    let Some(parent) = find_parent(d.objects, item) else { fail!("{item:?} has no superview") };
                    d.late_pending.push((sup, parent.get("id")));
                    let o = self.at(item)?;
                    self.fill(late, o);
                }
            }
            "window" | "view" | "customView" | "textField" | "secureTextField" | "gridView" | "button" | "popUpButton" | "imageView" | "box" | "scrollView" | "textView" | "tableView"
            | "outlineView" | "tableCellView" | "progressIndicator" => {
                let mut parent = find_parent(d.objects, dest);
                if let Some(gc) = parent.filter(|p| p.tag == "gridCell") {
                    // a gridCell content's superview is the gridView
                    parent = d.objects.iter_tag("gridView").into_iter().find(|gv| gv.findall("gridCells/gridCell").iter().any(|c| c.get("id") == gc.get("id")));
                }
                match parent {
                    // a subview built by an outlet before its superview keeps the superview as a forward reference
                    Some(p) => {
                        let late = self.late();
                        self.build(el, Some(late), &mut Guides::new(), Some(late))?;
                        d.late_pending.push((late, p.get("id")));
                    }
                    None => {
                        self.build(el, None, &mut Guides::new(), Some(d.owner))?;
                    }
                }
            }
            _ => fail!("connection destination {dest:?} not supported"),
        }
        Ok(())
    }

    fn action(&mut self, d: &mut Doc<'a>, src_el: &'a El, conn: &'a El) -> R<()> {
        let c = self.o("NSNibControlConnector");
        let src = match self.get(src_el.get("id")) {
            Some(s) => s,
            None => {
                let Some(parent) = menu_parent(d.objects, src_el.get("id")) else { fail!("action source {:?} not built", src_el.get("id")) };
                let late = self.late();
                let s = self.menu_item(src_el, late)?;
                d.late_menus.push((late, parent.get("id")));
                s
            }
        };
        self.r(c, "NSSource", src);
        if let Some(t) = conn.get("target").filter(|t| *t != "-1") {
            let Some(t) = self.get(Some(t)) else { fail!("action target {t} not built") };
            self.r(c, "NSDestination", t);
        }
        self.so(c, "NSLabel", conn.get("selector"))?;
        self.push(d.conns, c);
        d.conn_objs.push(c);
        Ok(())
    }

    /// An NSNibBindingConnector; a userDefaultsController destination builds here (its row: controller, owner)
    fn binding(&mut self, d: &Doc<'a>, src_el: &'a El, conn: &'a El) -> R<(Id, Option<Pr<'a>>)> {
        let c = self.o("NSNibBindingConnector");
        let Some(src) = self.get(src_el.get("id")) else { fail!("binding source {:?} not built", src_el.get("id")) };
        self.r(c, "NSSource", src);
        let dest = conn.get("destination");
        let mut row = None;
        if self.get(dest).is_none() {
            let Some(el) = find_id(d.objects, dest)?.filter(|e| e.tag == "userDefaultsController") else { fail!("binding destination {dest:?} not found") };
            let u = self.o("NSUserDefaultsController");
            // representsSharedInstance=YES archives NSSharedInstance false (Apple YES);
            // appliesImmediately defaults to YES in AppKit, so only explicit "NO" archives Val::True (Apple NO).
            if el.get("representsSharedInstance") == Some("YES") {
                self.t(u, "NSSharedInstance", false);
            } else {
                self.t(u, "NSAppliesImmediately", el.get("appliesImmediately") == Some("NO"));
            }
            self.set(dest, u);
            row = Some(Pr::P(u, Some(d.owner)));
        }
        let t = self.at(dest)?;
        self.r(c, "NSDestination", t);
        let (name, kp) = (conn.get("name"), conn.get("keyPath"));
        self.s(c, "NSLabel", &format!("{}: {}", name.unwrap_or("None"), kp.unwrap_or("None")));
        self.so(c, "NSBinding", name)?;
        self.so(c, "NSKeyPath", kp)?;
        if let Some(opts) = conn.find("dictionary[@key='options']") {
            let dict = self.arr("NSDictionary");
            self.r(c, "NSOptions", dict);
            for o in &opts.kids {
                let Some(k) = o.get("key") else { fail!("a binding option without a key") };
                self.push_s(dict, k);
                let v = match o.tag.as_str() {
                    // bools archive inverted
                    "bool" => self.pooled(Some(format!("bool:s:{:?}", o.get("value"))), |m| {
                        let n = m.o("NSNumber");
                        m.t(n, "NS.boolval", o.get("value") != Some("YES"));
                        Ok(n)
                    })?,
                    "integer" => {
                        let v = int(o.get("value"))?;
                        self.number(if (-128..=127).contains(&v) { Val::I8(v) } else { Val::I32(v) })
                    }
                    "string" => self.b.string(o.text.as_deref().unwrap_or("")),
                    t => fail!("binding option <{t}> not probed"),
                };
                self.push(dict, v);
            }
        }
        self.i8(c, "NSNibBindingConnectorVersion", 2);
        Ok((c, row))
    }

    /// NSObjectsKeys rows in document pre-order: the element, its cell, its content, its subviews, its constraints
    fn collect(&mut self, el: &'a El, parent: Id, keys: &mut Vec<Pr<'a>>) -> R<()> {
        let Some(obj) = self.get(el.get("id")) else { return Ok(()) };
        let row = |keys: &mut Vec<Pr<'a>>, o: Id, p: Id| keys.push(Pr::P(o, Some(p)));
        row(keys, obj, parent);
        if el.tag == "gridView" {
            self.grid_keys(el, obj, keys)?;
        }
        if matches!(el.tag.as_str(), "textField" | "button") {
            let c = self.at(Some(&cell_key(el.get("id"))?))?;
            row(keys, c, obj);
        }
        if el.tag == "popUpButton" {
            let Some(cell_el) = el.find("popUpButtonCell[@key='cell']") else { fail!("<popUpButton> without a cell") };
            let Some(menu_el) = cell_el.find("menu[@key='menu']") else { fail!("<popUpButtonCell> without a menu") };
            let c = self.at(Some(&cell_key(el.get("id"))?))?;
            row(keys, c, obj);
            let (menu, cell) = (self.at(menu_el.get("id"))?, self.at(cell_el.get("id"))?);
            row(keys, menu, cell);
            let Some(items) = menu_el.find("items") else { fail!("<menu> without items") };
            for it in &items.kids {
                let i = self.at(it.get("id"))?;
                row(keys, i, menu);
            }
        }
        if let Some(cv) = el.find("view[@key='contentView']") {
            self.collect(cv, obj, keys)?;
        }
        if matches!(el.tag.as_str(), "tableView" | "outlineView") {
            self.table_keys(el, obj, keys)?;
        }
        if el.tag == "scrollView" {
            if let Some(clip) = el.find("clipView[@key='contentView']") {
                if let Some(c) = self.get(clip.get("id")) {
                    row(keys, c, obj);
                    for child in clip.find("subviews").map_or(&[][..], |s| &s.kids) {
                        self.collect(child, c, keys)?;
                    }
                }
            }
            for k in ["horizontalScroller", "verticalScroller"] {
                if let Some(s) = el.find(&format!("scroller[@key='{k}']")).and_then(|s| self.get(s.get("id"))) {
                    row(keys, s, obj);
                }
            }
        }
        for child in el.find("subviews").map_or(&[][..], |s| &s.kids) {
            self.collect(child, obj, keys)?;
        }
        if el.tag == "imageView" {
            if let Some(c) = self.get(Some(&cell_key(el.get("id"))?)) {
                row(keys, c, obj);
            }
        }
        self.cons_rows(el.get("id"), obj, keys);
        Ok(())
    }

    /// The rows of a view's constraints (those built), in Apple's order
    fn cons_rows(&self, id: Option<&str>, obj: Id, keys: &mut Vec<Pr<'a>>) {
        for c in self.cons_order.get(&key(id)).into_iter().flatten() {
            if let Some(o) = self.get(*c) {
                keys.push(Pr::P(o, Some(obj)));
            }
        }
    }

    /// A grid's rows: rows, columns, then per gridCell: cell, content, the content's cell and constraints
    fn grid_keys(&self, el: &'a El, obj: Id, keys: &mut Vec<Pr<'a>>) -> R<()> {
        let (rows, cols, cells) = self.grids.get(&key(el.get("id"))).cloned().unwrap_or_default();
        for o in rows.into_iter().chain(cols) {
            keys.push(Pr::P(o, Some(obj)));
        }
        for c in el.findall("gridCells/gridCell") {
            let (Some(&cell), Some(content)) = (cells.get(&key(c.get("id"))), c.find("*[@key='contentView']")) else { continue };
            keys.push(Pr::P(cell, Some(obj)));
            let Some(f) = self.get(content.get("id")) else { continue };
            keys.push(Pr::P(f, Some(cell)));
            let ck = cell_key(content.get("id"))?;
            if let Some(fc) = self.get(Some(&ck)).filter(|_| content.find("*[@key='cell']").is_some()) {
                keys.push(Pr::P(fc, Some(f)));
            }
            self.cons_rows(content.get("id"), f, keys);
        }
        Ok(())
    }

    fn menu_keys(&mut self, el: &'a El, parent: Id, keys: &mut Vec<Pr<'a>>) -> R<()> {
        let mo = match self.get(el.get("id")) {
            Some(o) => o,
            None => self.menu(el)?,
        };
        keys.push(Pr::P(mo, Some(parent)));
        for it in el.find("items").map_or(&[][..], |i| &i.kids) {
            let io = match self.get(it.get("id")) {
                Some(o) => o,
                None => self.menu_item(it, mo)?,
            };
            keys.push(Pr::P(io, Some(mo)));
            if let Some(sub) = it.find("menu[@key='submenu']") {
                self.menu_keys(sub, io, keys)?;
            }
        }
        Ok(())
    }
}

/// (source element, connection) pairs in document pre-order
fn conn_blocks(objects: &El) -> Vec<(&El, &El)> {
    fn conns<'e>(el: &'e El, out: &mut Vec<(&'e El, &'e El)>) {
        for c in el.findall("connections") {
            out.extend(c.kids.iter().map(|k| (el, k)));
        }
    }
    fn menu<'e>(el: &'e El, out: &mut Vec<(&'e El, &'e El)>) {
        conns(el, out);
        for it in el.find("items").map_or(&[][..], |i| &i.kids) {
            menu(it, out);
        }
        if let Some(s) = el.find("menu[@key='submenu']") {
            menu(s, out);
        }
    }
    fn walk<'e>(el: &'e El, out: &mut Vec<(&'e El, &'e El)>) {
        conns(el, out);
        for tag in ["buttonCell", "popUpButtonCell"] {
            for cell in el.findall(&format!("{tag}[@key='cell']")) {
                walk(cell, out);
                for m in cell.findall("menu[@key='menu']") {
                    menu(m, out);
                }
            }
        }
        for k in ["view[@key='contentView']", "clipView[@key='contentView']"] {
            if let Some(c) = el.find(k) {
                walk(c, out);
            }
        }
        for child in el.find("subviews").map_or(&[][..], |s| &s.kids) {
            walk(child, out);
        }
        for pv in el.findall("prototypeCellViews/tableCellView").into_iter().chain(el.findall("tableColumns/tableColumn/prototypeCellViews/tableCellView")) {
            walk(pv, out);
        }
    }
    let mut out = vec![];
    for el in &objects.kids {
        match el.tag.as_str() {
            "menu" => menu(el, &mut out),
            "customObject" | "window" | "customView" | "view" | "scrollView" | "tableView" | "outlineView" => walk(el, &mut out),
            _ => {}
        }
    }
    out
}

/// The element whose subviews hold ID (or the gridCell whose contentView it is)
fn find_parent<'e>(root: &'e El, id: Option<&str>) -> Option<&'e El> {
    let all = root.iter();
    all.iter()
        .find(|e| e.find("subviews").is_some_and(|s| s.kids.iter().any(|c| c.get("id") == id)))
        .copied()
        .or_else(|| root.iter_tag("gridCell").into_iter().find(|gc| gc.find("*[@key='contentView']").is_some_and(|c| c.get("id") == id)))
}

/// The menu whose items hold ID
fn menu_parent<'e>(objects: &'e El, id: Option<&str>) -> Option<&'e El> {
    objects.iter_tag("menu").into_iter().find(|m| m.find("items").is_some_and(|i| i.kids.iter().any(|it| it.get("id") == id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_apple_writes_them() {
        assert_eq!(g(13.0).unwrap(), "13");
        assert_eq!(g(-0.0).unwrap(), "0");
        assert_eq!(g(0.5).unwrap(), "0.5");
        assert_eq!(g(1e20).unwrap(), "1e+20");
        assert!(g(f64::NAN).is_err());
        assert!(f32v(1e39).is_err());
        assert_eq!(f32v(f64::INFINITY).unwrap(), f64::INFINITY);
        assert_eq!(fit(-1), Val::I64(-1));
        assert_eq!(fit(2049), Val::I16(2049));
        assert_eq!(fit32(-129), Val::I16(-129));
        assert_eq!(b64("dw==").unwrap(), b"w");
        assert!(b64("dw").is_err());
        for (s, want) in [("QQ==QQ", &b"A\x04\x10"[..]), ("QUI=Q", b"AB\x10"), ("QQ=x=", b"A\x0c"), ("Q=Q==", b"A"), ("QUJD", b"ABC")] {
            assert_eq!(b64(s).unwrap(), want, "{s}");
        }
        for s in ["d!w==junk", "QQ=", "QQ==Q", "QUI=QQ", "Q==="] {
            assert!(b64(s).is_err(), "{s}");
        }
        assert!(b64("d").is_err());
        assert!(b64("dwx").is_err());
    }

    #[test]
    fn catalog_colors_have_valid_floats_and_srgb_for_rgba() {
        for &(name, payload, comps) in CATALOG_COLORS {
            let p_str = std::str::from_utf8(payload.strip_suffix(b"\0").unwrap()).unwrap();
            let c_str = std::str::from_utf8(comps).unwrap();
            for tok in p_str.split_whitespace().chain(c_str.split_whitespace()) {
                assert!(tok.parse::<f64>().is_ok(), "{name}: invalid float token {tok:?}");
            }
        }
        let mut m = M::new(&Ctx::default(), false, false);
        let id = m.catalog_color(Some("System"), Some("controlAccentColor")).unwrap();
        let inner = match m.b.objs[id].values.iter().find(|(k, _)| k == "NSColor").unwrap().1 {
            Val::Ref(r) => r,
            _ => panic!("expected inner color ref"),
        };
        assert!(m.b.objs[inner].values.iter().any(|(k, v)| k == "NSColorSpace" && *v == Val::I8(1)));
        assert!(m.b.objs[inner].values.iter().any(|(k, _)| k == "NSRGB"));

        let gray_id = m.catalog_color(Some("System"), Some("underPageBackgroundColor")).unwrap();
        let gray_inner = match m.b.objs[gray_id].values.iter().find(|(k, _)| k == "NSColor").unwrap().1 {
            Val::Ref(r) => r,
            _ => panic!("expected inner gray ref"),
        };
        assert!(m.b.objs[gray_inner].values.iter().any(|(k, v)| k == "NSColorSpace" && *v == Val::I8(3)));
        assert!(m.b.objs[gray_inner].values.iter().any(|(k, v)| k == "NSWhite" && *v == Val::Data(b"0.8\0".to_vec())));
    }

    #[test]
    fn mac_booleans_have_correct_apple_polarity() {
        // Val::False == Apple YES, Val::True == Apple NO
        let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.Cocoa.XIB" version="3.0" targetRuntime="MacOSX.Cocoa">
    <objects>
        <customObject id="-2" userLabel="File's Owner" customClass="Owner"/>
        <customObject id="-1" userLabel="First Responder" customClass="FirstResponder"/>
        <customObject id="-3" userLabel="Application" customClass="NSObject"/>
        <window title="W" visibleAtLaunch="YES" id="w-1">
            <rect key="contentRect" x="0" y="0" width="200" height="200"/>
            <rect key="screenRect" x="0" y="0" width="1440" height="900"/>
            <view key="contentView" id="cv-1">
                <rect key="frame" x="0" y="0" width="200" height="200"/>
                <subviews>
                    <stepper id="st-1">
                        <rect key="frame" x="10" y="10" width="19" height="27"/>
                        <stepperCell key="cell" autorepeat="YES" id="stc-1"/>
                    </stepper>
                    <imageView id="iv-1">
                        <rect key="frame" x="40" y="10" width="32" height="32"/>
                        <imageCell key="cell" editable="YES" id="ivc-1"/>
                        <connections>
                            <binding destination="ud-1" name="value" keyPath="values.foo" id="b-1"/>
                        </connections>
                    </imageView>
                    <scrollView borderType="none" autohidesScrollers="YES" hasHorizontalScroller="YES" id="sv-1">
                        <rect key="frame" x="0" y="50" width="200" height="100"/>
                        <clipView key="contentView" id="clip-1">
                            <rect key="frame" x="0" y="0" width="200" height="100"/>
                            <subviews>
                                <tableView verticalHuggingPriority="750" allowsExpansionToolTips="YES" columnAutoresizingStyle="lastColumnOnly" columnReordering="NO" columnResizing="NO" autosaveColumns="NO" rowHeight="96" typeSelect="NO" viewBased="YES" id="tv-1">
                                    <rect key="frame" x="0" y="0" width="200" height="100"/>
                                    <color key="backgroundColor" name="controlBackgroundColor" catalog="System"/>
                                    <tableColumns>
                                        <tableColumn identifier="c1" width="100" id="col-1">
                                            <tableHeaderCell key="headerCell" title="H"/>
                                            <textFieldCell key="dataCell" title="T" id="dc-1"/>
                                            <sortDescriptor key="sortDescriptorPrototype" sortKey="name" ascending="YES"/>
                                        </tableColumn>
                                    </tableColumns>
                                </tableView>
                            </subviews>
                        </clipView>
                    </scrollView>
                    <textView textCompletion="YES" id="tv-text">
                        <rect key="frame" x="0" y="160" width="100" height="20"/>
                        <color key="backgroundColor" name="textBackgroundColor" catalog="System"/>
                    </textView>
                </subviews>
            </view>
        </window>
        <userDefaultsController appliesImmediately="YES" id="ud-1"/>
    </objects>
</document>"#;
        let doc = crate::dev::xmltree::parse(xib.as_bytes()).unwrap();
        let raw = compile(&Ctx::default(), &doc, "Test.xib").unwrap();
        let arch = super::super::nib::Archive::parse(&raw).unwrap();
        let find_bool = |cls: &str, key: &str| {
            arch.objects.iter().enumerate().find(|(i, _)| arch.class_of(*i) == cls).and_then(|(_, o)| {
                o.values.clone().find(|&vi| arch.keys[arch.values[vi].key] == key).map(|vi| arch.values[vi].val.clone())
            })
        };
        assert_eq!(find_bool("NSUserDefaultsController", "NSAppliesImmediately"), Some(Val::False));
        assert_eq!(find_bool("NSStepperCell", "NSAutorepeat"), Some(Val::False));
        assert_eq!(find_bool("NSImageView", "NSEditable"), Some(Val::False));
        assert_eq!(find_bool("NSSortDescriptor", "NSAscending"), Some(Val::False));
        assert_eq!(find_bool("NSTextViewSharedData", "NSAutomaticTextCompletionDisabled"), Some(Val::True));

        // Explicit "NO" must archive Val::True (Apple NO) for all four default-YES AppKit properties,
        // and textCompletion="NO" must archive Val::False (Disabled = Apple YES).
        let xib_no = xib
            .replace("autorepeat=\"YES\"", "autorepeat=\"NO\"")
            .replace("editable=\"YES\"", "editable=\"NO\"")
            .replace("ascending=\"YES\"", "ascending=\"NO\"")
            .replace("appliesImmediately=\"YES\"", "appliesImmediately=\"NO\"")
            .replace("textCompletion=\"YES\"", "textCompletion=\"NO\"");
        let doc_no = crate::dev::xmltree::parse(xib_no.as_bytes()).unwrap();
        let raw_no = compile(&Ctx::default(), &doc_no, "TestNo.xib").unwrap();
        let arch_no = super::super::nib::Archive::parse(&raw_no).unwrap();
        let find_bool_no = |cls: &str, key: &str| {
            arch_no.objects.iter().enumerate().find(|(i, _)| arch_no.class_of(*i) == cls).and_then(|(_, o)| {
                o.values.clone().find(|&vi| arch_no.keys[arch_no.values[vi].key] == key).map(|vi| arch_no.values[vi].val.clone())
            })
        };
        assert_eq!(find_bool_no("NSUserDefaultsController", "NSAppliesImmediately"), Some(Val::True));
        assert_eq!(find_bool_no("NSStepperCell", "NSAutorepeat"), Some(Val::True));
        assert_eq!(find_bool_no("NSImageView", "NSEditable"), Some(Val::True));
        assert_eq!(find_bool_no("NSSortDescriptor", "NSAscending"), Some(Val::True));
        assert_eq!(find_bool_no("NSTextViewSharedData", "NSAutomaticTextCompletionDisabled"), Some(Val::False));
    }
}
