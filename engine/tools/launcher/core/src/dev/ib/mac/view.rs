//! Windows, views and controls: each object's values in Apple's order, children built depth-first (a subview complete,
//! cell included, before its superview's frame), constraints after the subtree.
use super::*;

const STYLE_MASK: &str =
    "titled=1,closable=2,miniaturizable=4,resizable=8,utility=16,docModal=64,fullSizeContentView=32768,nonactivatingPanel=128,texturedBackground=256,unifiedTitleAndToolbar=4096,borderless=0";
const STRUTS: &str = "leftStrut=524288,rightStrut=1048576,topStrut=2097152,bottomStrut=4194304";
const COLLECTION_BEHAVIOR: &str = "fullScreenPrimary=128,fullScreenAuxiliary=256,canJoinAllSpaces=1,moveToActiveSpace=2";
const TABBING_MODE: [(&str, i64); 3] = [("automatic", 0), ("preferred", 1), ("disallowed", 2)];
const TOOLBAR_STYLE: [(&str, i64); 5] = [("automatic", 0), ("expanded", 1), ("preference", 2), ("unified", 3), ("unifiedCompact", 4)];
/// NSControlTextAlignment, not NSTextAlignment (which NSCellFlags2 stores << 26)
pub(super) const CONTROL_ALIGN: [(&str, i64); 5] = [("left", 0), ("center", 1), ("right", 2), ("justified", 3), ("natural", 4)];
pub(super) const TEXT_ALIGN: [(&str, i64); 5] = [("left", 0), ("right", 1), ("center", 2), ("justified", 3), ("natural", 4)];
/// NSLineBreakMode -> (the NSControl enum, the NSCellFlags2 bits)
const LINE_BREAK: [(&str, (i64, i64)); 6] =
    [("wordWrap", (0, 0)), ("charWrap", (1, 0x200)), ("clipping", (2, 0x400)), ("truncatingHead", (3, 0xC00)), ("truncatingTail", (4, 0x800)), ("truncatingMiddle", (5, 0xA00))];
const BUTTON_TYPE: [(&str, i64); 9] = [("push", 7), ("check", 3), ("switch", 3), ("radio", 4), ("bevel", 7), ("roundRect", 7), ("smallSquare", 7), ("help", 7), ("momentaryChange", 5)];
const BEZEL_STYLE: [(&str, i64); 7] = [("rounded", 1), ("regularSquare", 2), ("helpButton", 9), ("recessed", 6), ("roundedRect", 12), ("smallSquare", 10), ("texturedRounded", 12)];
const PUSH: &[&str] = &["pushIn", "lightByBackground", "lightByGray"];
const CHECK: &[&str] = &["changeContents", "doesNotDimImage", "lightByContents"];
/// (behavior attributes set YES, type, bezel, imagePosition, has image) -> NSButtonFlags, NSButtonFlags2
type Behavior = (&'static [&'static str], &'static str, &'static str, Option<&'static str>, bool, i64, i64);
const BUTTON_BEHAVIOR: [Behavior; 8] = [
    (PUSH, "push", "rounded", None, false, -2038415360, 129),
    (PUSH, "help", "helpButton", None, false, -2038415360, 161),
    (PUSH, "bevel", "rounded", Some("overlaps"), true, -2042085376, 129),
    (PUSH, "smallSquare", "smallSquare", Some("only"), true, -2034221056, 34),
    (PUSH, "smallSquare", "smallSquare", Some("overlaps"), true, -2033696768, 162),
    (PUSH, "roundRect", "roundedRect", None, false, -2046803968, 164),
    (CHECK, "check", "regularSquare", Some("left"), false, 1211650304, 2),
    (CHECK, "radio", "regularSquare", Some("left"), false, 1211650304, 2),
];
/// <popUpButtonCell type>: NSCellFlags, NSButtonFlags, NSButtonFlags2, NSBezelStyle, NSAuxButtonType
type Popup = (i64, i64, i64, i64, i64);
const POPUP_CELL: [(&str, Popup); 2] = [("push", (-2076180416, 109068288, 129, 1, 0)), ("recessed", (67108928, -1233108992, 173, 13, 1))];
const MENU_SYSTEM_NAME: [(&str, &str); 5] = [("main", "_NSMainMenu"), ("apple", "_NSAppleMenu"), ("services", "_NSServicesMenu"), ("window", "_NSWindowsMenu"), ("help", "_NSHelpMenu")];
/// keyEquivalentModifierMask bits over NSCommandKeyMask
const MENU_MOD_BITS: [(&str, i64); 3] = [("option", 524288), ("shift", 131072), ("control", 262144)];
const DRAG_TYPES: [&str; 8] = [
    "Apple PDF pasteboard type",
    "Apple PICT pasteboard type",
    "Apple PNG pasteboard type",
    "NSFilenamesPboardType",
    "NeXT TIFF v4.0 pasteboard type",
    "com.apple.NSFilePromiseItemMetaData",
    "com.apple.pasteboard.promised-file-content-type",
    "dyn.ah62d4rv4gu8yc6durvwwa3xmrvw1gkdusm1044pxqyuha2pxsvw0e55bsmwca7d3sbwu",
];
const FLT_MIN: f64 = 1.1754943508222875e-38;

/// How a view's <constraints> treats one an outlet already built: reused (any id / a non-empty id) or built again
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Reuse {
    Fresh,
    Any,
    Truthy,
}

fn differs(v: Option<&str>, d: &str) -> bool {
    v.is_some_and(|v| v != d)
}

fn line_break(lb: &str) -> R<(i64, i64)> {
    look(&LINE_BREAK, Some(lb)).map_or_else(|| no(format!("lineBreakMode {lb} not probed")), Ok)
}

/// The first <value key=KEY> as "{w, h}" text and its height text
fn size_value(el: &El, k: &str) -> R<(String, String)> {
    let Some(v) = el.find(&format!("value[@key='{k}']")) else { fail!("<{}> without value {k}", el.tag) };
    Ok((gs(v.get("width"))?, gs(v.get("height"))?))
}

fn window_rect(el: &El) -> R<String> {
    let Some(r) = el.find("rect[@key='contentRect']") else { fail!("<window> without contentRect") };
    // visible at launch with no initialPositionMask: centered on its screenRect
    if el.get("visibleAtLaunch") != Some("NO") && el.find("windowPositionMask[@key='initialPositionMask']").is_none() {
        if let Some(s) = el.find("rect[@key='screenRect']") {
            let x = (num(s.get("width"))? - num(r.get("width"))?) / 2.0;
            let y = (num(s.get("height"))? - num(r.get("height"))?) / 2.0;
            return Ok(format!("{{{{{}, {}}}, {{{}, {}}}}}", g(x)?, g(y)?, gs(r.get("width"))?, gs(r.get("height"))?));
        }
    }
    rect_str(r)
}

/// A viewLayoutGuide's id: the declared one, else `<view id>#<kind>`
fn guide_id(el: &El, kind: &str) -> Option<String> {
    match el.findall("viewLayoutGuide").into_iter().find(|g| g.get("key") == Some(kind)) {
        Some(g) => g.get("id").map(String::from),
        None => Some(format!("{}#{kind}", el.get("id").unwrap_or("None"))),
    }
}

/// Apple's macOS order of a view's constraints (ibtool 27.0 probes): grouped by the item's subview index (a grandchild
/// inside its direct-subview ancestor's group, after it), owner-side constraints first ordered by relation then
/// attribute, the rest by attribute, relation, the other item's index
fn order<'e>(view: &El, cons: Vec<&'e El>) -> R<Vec<&'e El>> {
    const OWNER_ORDER: [&str; 8] = ["width", "height", "centerX", "centerY", "trailing", "leading", "bottom", "top"];
    const OTHER_ORDER: [&str; 10] = ["centerX", "trailing", "leading", "centerY", "bottom", "top", "baseline", "firstBaseline", "width", "height"];
    let owner = view.get("id");
    let mut par: HashMap<&str, Option<&str>> = HashMap::new();
    fn walk<'x>(e: &'x El, aid: Option<&'x str>, par: &mut HashMap<&'x str, Option<&'x str>>) {
        for ch in &e.kids {
            match ch.get("id").filter(|i| !i.is_empty()) {
                Some(cid) => {
                    par.insert(cid, aid);
                    walk(ch, Some(cid), par);
                }
                None => walk(ch, aid, par),
            }
        }
    }
    walk(view, owner, &mut par);
    let guides: Vec<Option<&str>> = view.findall("viewLayoutGuide").iter().map(|g| g.get("id")).collect();
    let mut index: Vec<(Option<&str>, f64)> = vec![];
    let mut origin: Vec<Option<&str>> = vec![];
    for (i, sv) in view.find("subviews").map_or(&[][..], |s| &s.kids).iter().enumerate() {
        index.retain(|x| x.0 != sv.get("id"));
        index.push((sv.get("id"), i as f64));
        if let Some(r) = sv.find("rect[@key='frame']") {
            num(r.get("x"))?;
            num(r.get("y"))?;
            origin.push(sv.get("id"));
        } else if super::super::xib::FRAMELESS_TAGS.contains(&sv.tag.as_str()) {
            origin.push(sv.get("id"));
        }
    }
    let idx = |k: Option<&str>| index.iter().find(|x| x.0 == k).map(|x| x.1);
    // the direct-subview ancestor's index and the depth below it
    let ancestor = |item: Option<&str>| -> Option<(f64, f64)> {
        let (mut anc, mut depth) = (item, 0.0);
        while anc.is_some() && idx(anc).is_none() {
            anc = anc.and_then(|a| par.get(a).copied().flatten());
            depth += 1.0;
        }
        anc.and(idx(anc)).map(|i| (i, depth))
    };
    let group = |item: Option<&str>| -> R<f64> {
        if let Some(i) = idx(item) {
            return Ok(i);
        }
        if guides.contains(&item) || item.is_none() || item == owner {
            return Ok(-1.0);
        }
        ancestor(item).map(|(i, d)| i + d / 10.0).map_or_else(|| no(format!("no frame for item {item:?}")), Ok)
    };
    let rel = |c: &El| match c.get("relation").unwrap_or("equal") {
        "lessThanOrEqual" => Ok(0.0),
        "greaterThanOrEqual" => Ok(1.0),
        "equal" => Ok(2.0),
        r => no(format!("relation {r}")),
    };
    let pos = |t: &[&str], a: Option<&str>| a.and_then(|a| t.iter().position(|x| *x == a)).map(|p| p as f64);
    let mut keyed = vec![];
    for c in cons {
        let first = if c.has("firstItem") { c.get("firstItem") } else { owner };
        let (second, fa, sa) = (c.get("secondItem"), c.get("firstAttribute"), c.get("secondAttribute"));
        let base = |a: Option<&'e str>| a.map(super::super::xib::margin_base);
        if guides.contains(&first) && second.is_some() && !guides.contains(&second) && second != owner {
            let r = rel(c)?;
            let Some(p) = pos(&OWNER_ORDER, base(sa)) else { fail!("constraint attribute {sa:?} to a guide") };
            let i = idx(second).unwrap_or(-1.0);
            keyed.push(([i, 2.0, p, r, i], c));
            continue;
        }
        let (item, attr, other, oattr) = if second.is_none() {
            (first, fa, None, None)
        } else if first == owner {
            (second, base(sa), first, fa)
        } else {
            (first, fa, second, sa)
        };
        if !(guides.contains(&item) || origin.contains(&item) || (item == owner && other.is_none()) || ancestor(item).is_some()) {
            fail!("constraint {:?}: no frame for item {item:?}", c.get("id"));
        }
        let r = rel(c)?;
        let k = if other == owner {
            match pos(&OWNER_ORDER, attr) {
                Some(p) if base(oattr) == attr => [group(item)?, 0.0, r, p, 0.0],
                _ => fail!("constraint {:?}: {attr:?}/{oattr:?} to the owner view; Apple's order unknown", c.get("id")),
            }
        } else {
            match (pos(&OTHER_ORDER, attr), oattr.is_none() || pos(&OTHER_ORDER, oattr).is_some()) {
                (Some(p), true) => [group(item)?, 1.0, p, r, idx(other).unwrap_or(-1.0)],
                _ => fail!("constraint {:?}: attribute {attr:?}/{oattr:?}; Apple's order unknown", c.get("id")),
            }
        };
        keyed.push((k, c));
    }
    keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(keyed.into_iter().map(|x| x.1).collect())
}

impl<'a> M<'a> {
    /// One element: its object and its (object, parent) rows
    pub(super) fn build(&mut self, el: &'a El, sup: Option<Id>, guides: &mut Guides, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        match el.tag.as_str() {
            "textField" | "secureTextField" => self.field(el, sup, parent),
            "view" | "customView" | "stackView" | "gridView" => self.view(el, sup, guides, parent),
            "button" => self.button(el, sup, parent),
            "stepper" => self.stepper(el, sup, parent),
            "popUpButton" => self.popup(el, sup, parent),
            "imageView" => self.image_view(el, sup, parent),
            "scrollView" => self.scroll_view(el, sup, parent),
            "tableView" | "outlineView" => {
                let o = self.table_view(el, sup)?;
                Ok((o, vec![Pr::P(o, parent), Pr::Table(el)]))
            }
            "tableCellView" => self.table_cell_view(el, sup, parent, None),
            "box" => self.boxed(el, sup, parent),
            "progressIndicator" => self.progress(el, sup, parent),
            "visualEffectView" => self.effect_view(el, sup, parent),
            "textView" => {
                let o = self.text_view(el, sup)?;
                self.set(el.get("id"), o);
                Ok((o, vec![Pr::P(o, parent)]))
            }
            "window" => self.window(el, parent, None),
            t => fail!("unsupported element <{t}>"),
        }
    }

    /// A <window> as NSWindowTemplate; OBJ is the template a visible-at-launch window allocated first
    pub(super) fn window(&mut self, el: &'a El, parent: Option<Id>, obj: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let o = obj.unwrap_or_else(|| self.o("NSWindowTemplate"));
        let mask = el.find("windowStyleMask[@key='styleMask']");
        let bits = |e: Option<&El>, t: &'static str| e.map_or(0, |m| super::super::xib::pairs(t).filter(|(n, _)| m.get(n) == Some("YES")).fold(0, |a, (_, b)| a | b));
        self.v(o, "NSWindowStyleMask", fit32(bits(mask, STYLE_MASK)));
        if mask.is_some_and(|m| m.get("resizable") == Some("YES") && m.get("titled") != Some("YES")) {
            self.t(o, "NSWindowAllowNontitledResizable", true);
        }
        self.i8(o, "NSWindowBacking", 2);
        let r = window_rect(el)?;
        self.s(o, "NSWindowRect", &r);
        // 0x60000000 | hidesOnDeactivate << 31 | strut bits (no position mask: all four)
        let mut flags = 0x6000_0000 | if el.get("hidesOnDeactivate") == Some("YES") { 0x8000_0000 } else { 0 };
        flags |= match el.find("windowPositionMask[@key='initialPositionMask']") {
            Some(p) => bits(Some(p), STRUTS),
            None => 0x780000,
        };
        self.v(o, "NSWTFlags", if flags > 0x7FFF_FFFF { Val::I64(flags - 0x1_0000_0000) } else { Val::I32(flags) });
        let t = self.title(Some(el.get("id").unwrap_or("")), Some(el.get("title").unwrap_or("")))?;
        self.r(o, "NSWindowTitle", t);
        self.s(o, "NSWindowSubtitle", el.get("subtitle").unwrap_or(""));
        self.s(o, "NSWindowClass", el.get("customClass").unwrap_or("NSWindow"));
        self.nil(o, "NSViewClass");
        match el.get("identifier").filter(|i| !i.is_empty()) {
            Some(i) => self.s(o, "NSUserInterfaceItemIdentifier", i),
            None => self.nil(o, "NSUserInterfaceItemIdentifier"),
        }
        let (mut min, mut max) = (None, None);
        for v in el.findall("value") {
            match v.get("key") {
                Some("minSize") => min = Some(size_value(el, "minSize")?),
                Some("maxSize") => max = Some(size_value(el, "maxSize")?),
                _ => {}
            }
        }
        for (k, s) in [("NSWindowContentMaxSize", &max), ("NSWindowContentMinSize", &min)] {
            if let Some((w, h)) = s {
                self.s(o, k, &format!("{{{w}, {h}}}"));
            }
        }
        let mut pairs = vec![Pr::P(o, parent)];
        match el.find("view[@key='contentView']") {
            Some(cv) => {
                // the content view archives the constraint-solved canvas frame
                self.cv_rect = cv.find("rect[@key='frame']");
                if let Some(cr) = el.find("rect[@key='contentRect']") {
                    self.cv_content = Some((num(cr.get("width"))?, num(cr.get("height"))?));
                } else {
                    self.cv_content = None;
                }
                let (c, p) = self.build(cv, None, &mut Guides::new(), Some(o))?;
                self.cv_rect = None;
                self.r(o, "NSWindowView", c);
                pairs.extend(p);
            }
            None => {
                self.cv_rect = None;
                self.nil(o, "NSWindowView");
            }
        }
        let r = frame_rect(el, "screenRect")?;
        self.s(o, "NSScreenRect", &r);
        if let Some((w, h)) = &min {
            // the title bar: +24 for NSPanels, +32 for windows
            let delta = if el.get("customClass") == Some("NSPanel") { 24.0 } else { 32.0 };
            let s = format!("{{{w}, {}}}", g(num(Some(h))? + delta)?);
            self.s(o, "NSMinSize", &s);
        }
        let s = match &max {
            Some((w, h)) => format!("{{{w}, {}}}", g(num(Some(h))? + 24.0)?),
            None => "{10000000000000, 10000000000000}".into(),
        };
        self.s(o, "NSMaxSize", &s);
        if let Some(n) = el.get("frameAutosaveName") {
            self.s(o, "NSFrameAutosaveName", n);
        }
        if let Some(c) = el.find("windowCollectionBehavior[@key='collectionBehavior']") {
            self.v(o, "NSWindowCollectionBehavior", Val::I16(bits(Some(c), COLLECTION_BEHAVIOR)));
        }
        // stores the inverse of the attribute
        self.t(o, "NSWindowIsRestorable", el.get("restorable") == Some("NO"));
        self.s(o, "NSMinFullScreenContentSize", "{0, 0}");
        self.s(o, "NSMaxFullScreenContentSize", "{0, 0}");
        let attr = |k: &str| el.get(k).filter(|v| !v.is_empty());
        if let Some(v) = attr("titleVisibility") {
            if v != "hidden" {
                fail!("titleVisibility {v} not probed");
            }
            self.i8(o, "NSWindowTitleVisibility", 1);
        }
        if let Some(v) = attr("titlebarAppearsTransparent") {
            if v != "YES" {
                fail!("titlebarAppearsTransparent {v} not probed");
            }
            self.t(o, "NSTitlebarAppearsTransparent", false);
        }
        if let Some(v) = attr("separatorStyle") {
            if v != "none" {
                fail!("separatorStyle {v} not probed");
            }
            self.i8(o, "NSTitlebarSeparatorStyle", 1);
        }
        for (k, store, t) in [("tabbingMode", "NSWindowTabbingMode", &TABBING_MODE[..]), ("toolbarStyle", "NSWindowToolbarStyle", &TOOLBAR_STYLE[..])] {
            if let Some(v) = attr(k) {
                let Some(n) = look(t, Some(v)) else { fail!("{k} {v} not probed") };
                self.i8(o, store, n);
            }
        }
        if let Some(c) = attr("customClass") {
            let r = self.classref(Some(c), None, None)?;
            self.r(o, "IBClassReference", r);
        }
        self.set(el.get("id"), o);
        Ok((o, pairs))
    }

    /// <view> / <customView> / <stackView> / <gridView>: NSView or NSClassSwapper; subviews depth-first, then this
    /// view's frame, constraints, layout guides
    fn view(&mut self, el: &'a El, sup: Option<Id>, guides: &mut Guides, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let custom = el.tag == "customView" || el.get("customClass").is_some_and(|c| !c.is_empty());
        let o = self.o(match el.tag.as_str() {
            "stackView" => "NSStackView",
            "gridView" => "NSGridView",
            _ if custom => "NSClassSwapper",
            _ => "NSView",
        });
        if custom {
            let c = self.swift_class(el);
            self.s(o, "NSClassName", c.as_deref().unwrap_or("NSView"));
            self.s(o, "NSOriginalClassName", "NSView");
        }
        self.head(o, el, sup);
        self.set(el.get("id"), o);
        let mut keys = vec![Pr::P(o, parent)];
        let subs = el.find("subviews");
        if el.tag == "gridView" {
            // gridCell contentViews are the subviews, in document order
            let mut contents = vec![];
            for c in el.findall("gridCells/gridCell") {
                let Some(x) = c.find("*[@key='contentView']") else { fail!("<gridCell> without contentView") };
                contents.push(x);
            }
            self.add_subviews(&contents, o, Some(guides), &mut keys)?;
        } else if let Some(s) = subs {
            self.add_subviews(&s.kids.iter().collect::<Vec<_>>(), o, Some(guides), &mut keys)?;
        }
        self.view_frame(el, o, sup)?;
        if let Some(a) = el.get("alphaValue") {
            self.f(o, "NSViewAlphaValue", num(Some(a))?);
        }
        self.t(o, "NSViewWantsBestResolutionOpenGLSurface", false);
        if sup.is_some() && translates(el) {
            self.t(o, "NSDoNotTranslateAutoresizingMask", false);
        }
        self.constraints_and_guides(el, o, guides, &mut keys)?;
        if el.tag == "stackView" {
            self.stack_extras(el, o, subs.is_some())?;
        }
        if el.tag == "gridView" {
            self.grid_extras(el, o)?;
        }
        Ok((o, keys))
    }

    /// NSSubviews: each child built (or the one an outlet built first); a visual effect view gives each child its own
    /// guides (GUIDES None)
    fn add_subviews(&mut self, els: &[&'a El], o: Id, mut guides: Option<&mut Guides>, keys: &mut Vec<Pr<'a>>) -> R<()> {
        let arr = self.arr("NSMutableArray");
        self.r(o, "NSSubviews", arr);
        for &child in els {
            if let Some(e) = self.get(child.get("id")) {
                self.push(arr, e);
                continue;
            }
            let mut own = Guides::new();
            let (sub, pairs) = self.build(child, Some(o), guides.as_deref_mut().unwrap_or(&mut own), Some(o))?;
            self.push(arr, sub);
            keys.extend(pairs);
        }
        Ok(())
    }

    fn view_frame(&mut self, el: &El, o: Id, sup: Option<Id>) -> R<()> {
        if let Some(s) = sup {
            let zero = el.find("rect[@key='frame']").is_some_and(|r| matches!(r.get("x").unwrap_or("0"), "0" | "0.0") && matches!(r.get("y").unwrap_or("0"), "0" | "0.0"));
            self.frame(o, el, zero)?;
            self.r(o, "NSSuperview", s);
        } else if let Some(r) = self.cv_rect {
            // a window's content view: the constraint-solved canvas frame (a stale saved frame differs only in these
            // strings; Auto Layout re-fits at runtime)
            let (rw, rh) = (num(r.get("width"))?, num(r.get("height"))?);
            let (k, s) = match self.cv_content {
                None => ("NSFrameSize", size_str(el)?),
                Some((cw, ch)) if (rw, rh) == (cw, ch) => ("NSFrameSize", format!("{{{}, {}}}", g(cw)?, g(ch)?)),
                Some((cw, ch)) if rw == cw => ("NSFrame", format!("{{{{0, {}}}, {{{}, {}}}}}", g(ch - rh)?, g(cw)?, g(rh)?)),
                Some((_, ch)) if rh == ch => ("NSFrameSize", format!("{{{}, {}}}", g(rw)?, g(ch)?)),
                Some((cw, ch)) => ("NSFrameSize", format!("{{{}, {}}}", g(cw)?, g(ch)?)),
            };
            self.s(o, k, &s);
        } else {
            let s = size_str(el)?;
            self.s(o, "NSFrameSize", &s);
        }
        if el.get("wantsLayer") == Some("YES") {
            self.t(o, "NSViewIsLayerTreeHost", false);
        }
        Ok(())
    }

    /// NSFrameSize (ZERO origin) or NSFrame
    pub(super) fn frame(&mut self, o: Id, el: &El, zero: bool) -> R<()> {
        if zero {
            let s = size_str(el)?;
            self.s(o, "NSFrameSize", &s);
        } else {
            let s = frame_rect(el, "frame")?;
            self.s(o, "NSFrame", &s);
        }
        Ok(())
    }

    /// The origin of the frame rect is (0, 0) as a number (a missing rect fails)
    pub(super) fn zero_origin(el: &El) -> R<bool> {
        let Some(r) = el.find("rect[@key='frame']") else { fail!("<{}> without a frame", el.tag) };
        Ok(num_or(r.get("x"), 0.0)? == 0.0 && num_or(r.get("y"), 0.0)? == 0.0)
    }

    fn constraints_and_guides(&mut self, el: &'a El, o: Id, guides: &mut Guides, keys: &mut Vec<Pr<'a>>) -> R<()> {
        let gl = el.findall("viewLayoutGuide");
        let mut kinds: HashMap<String, &str> = HashMap::new();
        if !gl.is_empty() {
            if let Some(g) = gl.iter().find(|g| !matches!(g.get("key"), Some("safeArea" | "layoutMargins"))) {
                fail!("viewLayoutGuide {:?} not probed", g.get("key"));
            }
            for k in ["safeArea", "layoutMargins"] {
                kinds.insert(key(guide_id(el, k).as_deref()), k);
            }
        }
        let cons = self.cons(el, o, Reuse::Any, guides, &kinds)?;
        keys.extend(cons.iter().map(|&c| Pr::P(c, Some(o))));
        self.hug_keys(el, o)?;
        if gl.is_empty() {
            self.nil(o, "IBNSSafeAreaLayoutGuide");
            self.nil(o, "IBNSLayoutMarginsGuide");
        } else {
            let larr = self.arr("NSArray");
            for k in ["safeArea", "layoutMargins"] {
                let g = self.guide(guide_id(el, k).as_deref(), guides, &kinds)?;
                self.push(larr, g);
            }
            self.r(o, "NSViewLayoutGuides", larr);
            for (k, t) in [("IBNSSafeAreaLayoutGuide", 2), ("IBNSLayoutMarginsGuide", 1)] {
                let g = self.o("IBNSViewAutolayoutGuide");
                self.i8(g, "IBNSLayoutGuideSystemType", t);
                self.r(o, k, g);
            }
        }
        self.i8(o, "IBNSClipsToBounds", 0);
        Ok(())
    }

    /// A real NSLayoutGuide, made on first reference
    fn guide(&mut self, gid: Option<&str>, guides: &mut Guides, kinds: &HashMap<String, &str>) -> R<Id> {
        if let Some(&g) = guides.get(&key(gid)) {
            return Ok(g);
        }
        let Some(&kind) = kinds.get(&key(gid)) else { fail!("unknown guide {gid:?}") };
        let o = self.o("NSLayoutGuide");
        self.s(o, "NSLayoutGuideIdentifier", if kind == "safeArea" { "NSViewSafeAreaLayoutGuide" } else { "NSViewLayoutMarginsGuide" });
        for k in ["NSShouldBeArchived", "NSLayoutGuideNegativeSize", "NSLayoutGuideLockedToOwningView"] {
            self.t(o, k, false);
        }
        let sc = self.arr("NSMutableArray");
        self.r(o, "NSLayoutGuideSystemConstraints", sc);
        guides.insert(key(gid), o);
        Ok(o)
    }

    /// A view's <constraints> as NSViewConstraints, in Apple's order; returns the constraint objects
    pub(super) fn cons(&mut self, el: &'a El, o: Id, reuse: Reuse, guides: &mut Guides, kinds: &HashMap<String, &str>) -> R<Vec<Id>> {
        let list = el.find("constraints").map(|c| c.findall("constraint")).unwrap_or_default();
        if list.is_empty() {
            return Ok(vec![]);
        }
        let carr = self.arr("NSArray");
        let els = order(el, list)?;
        let mut cons = vec![];
        for c in &els {
            let built = match reuse {
                Reuse::Fresh => None,
                Reuse::Any => self.get(c.get("id")),
                Reuse::Truthy => c.get("id").filter(|i| !i.is_empty()).and_then(|i| self.get(Some(i))),
            };
            cons.push(match built {
                Some(x) => x,
                None => self.constraint(c, o, guides, kinds, None)?,
            });
        }
        self.cons_order.insert(key(el.get("id")), els.iter().map(|c| c.get("id")).collect());
        for &c in &cons {
            self.push(carr, c);
        }
        self.r(o, "NSViewConstraints", carr);
        Ok(cons)
    }

    pub(super) fn cons_fresh(&mut self, el: &'a El, o: Id) -> R<Vec<Id>> {
        self.cons(el, o, Reuse::Fresh, &mut Guides::new(), &HashMap::new())
    }

    /// NSLayoutConstraint (the iOS value order; guides are real objects). LATES collects items not built yet as
    /// forward references (a constraint built as an outlet destination)
    pub(super) fn constraint(&mut self, el: &'a El, owner: Id, guides: &mut Guides, kinds: &HashMap<String, &str>, mut lates: Option<&mut Vec<(Id, Option<&'a str>)>>) -> R<Id> {
        let o = self.o("NSLayoutConstraint");
        let first = self.item(el.get("firstItem"), owner, guides, kinds, lates.as_deref_mut())?;
        self.r(o, "NSFirstItem", first);
        let Some(fa) = el.get("firstAttribute") else { fail!("<constraint> missing firstAttribute") };
        let attrs = |m: &mut Self, a: &str, v2: &str, v1: &str| {
            m.i8(o, v2, super::super::xib::attr_num(a));
            m.i8(o, v1, super::super::xib::num(super::super::xib::ATTRIBUTES, super::super::xib::margin_base(a)).unwrap_or(0));
        };
        attrs(self, fa, "NSFirstAttributeV2", "NSFirstAttribute");
        if let Some(mul) = el.get("multiplier") {
            let v = num(Some(mul))?;
            if v != 1.0 {
                // stored as float32 widened to double
                let f = f32v(v)?;
                self.f(o, "NSMultiplier", f);
            }
        }
        match el.get("relation").unwrap_or("equal") {
            "greaterThanOrEqual" => self.i8(o, "NSRelation", 1),
            "lessThanOrEqual" => self.i8(o, "NSRelation", -1),
            _ => {}
        }
        if let Some(second) = el.get("secondItem") {
            let s = self.item(Some(second), owner, guides, kinds, lates)?;
            self.r(o, "NSSecondItem", s);
            let Some(sa) = el.get("secondAttribute") else { fail!("<constraint> secondItem without secondAttribute") };
            attrs(self, sa, "NSSecondAttributeV2", "NSSecondAttribute");
        }
        if el.get("symbolic") == Some("YES") {
            self.s(o, "NSSymbolicConstant", "NSSpace");
        } else if let Some(c) = el.get("constant") {
            let c = num(Some(c))?;
            self.f(o, "NSConstantV2", c);
            self.t(o, "NSShouldBeArchived", false);
            self.f(o, "NSConstant", c);
            if let Some(i) = el.get("id").filter(|i| !i.is_empty()) {
                self.set(Some(i), o);
            }
            return Ok(o);
        }
        self.t(o, "NSShouldBeArchived", false);
        if let Some(i) = el.get("id").filter(|i| !i.is_empty()) {
            self.set(Some(i), o);
        }
        Ok(o)
    }

    fn item(&mut self, item: Option<&'a str>, owner: Id, guides: &mut Guides, kinds: &HashMap<String, &str>, lates: Option<&mut Vec<(Id, Option<&'a str>)>>) -> R<Id> {
        if item.is_none_or(|i| i == "-2") {
            return Ok(owner);
        }
        if let Some(&g) = guides.get(&key(item)) {
            return Ok(g);
        }
        if kinds.contains_key(&key(item)) {
            return self.guide(item, guides, kinds);
        }
        if let Some(o) = self.get(item) {
            return Ok(o);
        }
        match lates {
            Some(l) => {
                let late = self.late();
                l.push((late, item));
                Ok(late)
            }
            None => fail!("reference to {item:?} before it is built"),
        }
    }

    /// NSHuggingPriority / NSAntiCompressionPriority when off the defaults
    fn hug_keys(&mut self, el: &El, o: Id) -> R<()> {
        let (h, v) = (el.get("horizontalHuggingPriority"), el.get("verticalHuggingPriority"));
        if differs(h, "250") || differs(v, "750") {
            let p = pair(h, 250.0, v, 750.0)?;
            self.s(o, "NSHuggingPriority", &p);
        }
        self.compression_keys(el, o)
    }

    fn compression_keys(&mut self, el: &El, o: Id) -> R<()> {
        let (h, v) = (el.get("horizontalCompressionResistancePriority"), el.get("verticalCompressionResistancePriority"));
        if differs(h, "750") || differs(v, "750") {
            let p = pair(h, 750.0, v, 750.0)?;
            self.s(o, "NSAntiCompressionPriority", &p);
        }
        Ok(())
    }

    fn f32(&mut self, o: Id, k: &str, v: f64) -> R<()> {
        let f = f32v(v)?;
        self.v(o, k, Val::F32(f as f32));
        Ok(())
    }

    /// A stack view's keys (empty stacks: arranged subviews are refused up front)
    fn stack_extras(&mut self, el: &El, o: Id, has_subviews: bool) -> R<()> {
        let align = el.get("alignment");
        let Some((stack, secondary)) = look(&[("bottom", (4, 4)), ("centerY", (10, 3)), ("firstBaseline", (12, 2))], align) else { fail!("stackView alignment {align:?} not probed") };
        if !matches!(el.get("orientation"), Some("horizontal" | "vertical")) {
            fail!("stackView orientation {:?} not probed", el.get("orientation"));
        }
        if el.get("distribution").unwrap_or("fill") != "fill" {
            fail!("stackView distribution {:?} not probed", el.get("distribution"));
        }
        self.i8(o, "NSStackViewOrientation", if el.get("orientation") == Some("horizontal") { 0 } else { 1 });
        self.i8(o, "NSStackViewSecondaryAlignment", secondary);
        self.i8(o, "NSStackViewAlignment", stack);
        for (k, a, d) in [
            ("NSStackViewVerticalClippingResistance", "verticalCompressionResistancePriority", 1000.0),
            ("NSStackViewHorizontalClippingResistance", "horizontalCompressionResistancePriority", 1000.0),
            ("NSStackViewVerticalHugging", "verticalStackHuggingPriority", 250.0),
            ("NSStackViewHorizontalHugging", "horizontalStackHuggingPriority", 250.0),
            ("NSStackViewSpacing", "spacing", 8.0),
        ] {
            let v = num_or(el.get(a), d)?;
            self.f32(o, k, v)?;
        }
        self.i8(o, "NSStackViewdistribution", 0);
        for edge in ["top", "left", "right", "bottom"] {
            self.f32(o, &format!("NSStackViewEdgeInsets.{edge}"), 0.0)?;
        }
        if has_subviews {
            let c = self.o("NSStackViewContainer");
            self.head_plain(c, 256);
            self.s(c, "NSFrameSize", "{0, 0}");
            self.t(c, "NSViewWantsBestResolutionOpenGLSurface", false);
            self.t(c, "NSDoNotTranslateAutoresizingMask", false);
            self.ib_tail(c);
            self.r(c, "NSStackViewContainerStackView", o);
            self.nil(c, "NSStackViewContainerViewToCustomAfterSpaceMap");
            self.nil(c, "NSStackViewContainerVisibilityPriorities");
            let ndv = self.arr("NSMutableArray");
            self.r(c, "NSStackViewContainerNonDroppedViews", ndv);
            self.r(o, "NSStackViewBeginningContainer", c);
        }
        // detachesHiddenViews="YES" archives false
        self.t(o, "NSStackViewDetachesHiddenViews", el.get("detachesHiddenViews") != Some("YES"));
        self.t(o, "NSStackViewHasFlatViewHierarchy", false);
        Ok(())
    }

    /// A view head without a superview and with fixed NSvFlags
    pub(super) fn head_plain(&mut self, o: Id, flags: i64) {
        self.nil(o, "NSNextResponder");
        self.nil(o, "NSNibTouchBar");
        self.v(o, "NSvFlags", Val::I16(flags));
    }

    /// The grid scaffolding after the frame: rows with their cells, columns on first use
    fn grid_extras(&mut self, el: &'a El, o: Id) -> R<()> {
        const XP: [(&str, i64); 2] = [("trailing", 3), ("leading", 2)];
        for k in ["rowSpacing", "columnSpacing"] {
            let v = num_or(el.get(k), 0.0)?;
            self.f(o, &format!("NSGrid_{k}"), v);
        }
        self.i8(o, "NSGrid_xPlacement", look(&XP, el.get("xPlacement")).unwrap_or(0));
        self.i8(o, "NSGrid_yPlacement", if el.get("yPlacement") == Some("center") { 4 } else { 0 });
        self.i8(o, "NSGrid_alignment", if el.get("rowAlignment") == Some("none") { 1 } else { 0 });
        let col_els = el.findall("columns/gridColumn");
        let rarr = self.arr("NSMutableArray");
        self.r(o, "NSGrid_rows", rarr);
        let (mut cols, mut rows, mut cells) = (HashMap::<String, Id>::new(), vec![], HashMap::new());
        let cell_els = el.findall("gridCells/gridCell");
        for r in el.findall("rows/gridRow") {
            let row = self.o("NSGridRow");
            rows.push(row);
            self.push(rarr, row);
            self.r(row, "NSGrid_owningGrid", o);
            self.i8(row, "NSGrid_yPlacement", 0);
            self.i8(row, "NSGrid_alignment", 0);
            self.f(row, "NSGrid_height", FLT_MIN);
            self.f(row, "NSGrid_topPadding", 0.0);
            self.f(row, "NSGrid_bottomPadding", 0.0);
            // no hidden attribute archives true
            self.t(row, "NSGrid_hidden", true);
            let carr = self.arr("NSMutableArray");
            self.r(row, "NSGrid_cells", carr);
            let rid = pred(r.get("id"))?;
            for c in cell_els.iter().filter(|c| c.get("row") == Some(rid)) {
                let cell = self.o("NSGridCell");
                cells.insert(key(c.get("id")), cell);
                self.push(carr, cell);
                self.r(cell, "NSGrid_owningRow", row);
                let col_id = key(c.get("column"));
                if !cols.contains_key(&col_id) {
                    // the last column element with that id (a dict built from the list)
                    let Some(col_el) = col_els.iter().rev().find(|x| key(x.get("id")) == col_id) else { fail!("gridCell column {:?} not declared", c.get("column")) };
                    let col = self.o("NSGridColumn");
                    cols.insert(col_id.clone(), col);
                    self.r(col, "NSGrid_owningGrid", o);
                    self.i8(col, "NSGrid_xPlacement", look(&XP, col_el.get("xPlacement")).unwrap_or(0));
                    self.f(col, "NSGrid_width", FLT_MIN);
                    self.f(col, "NSGrid_leadingPadding", 0.0);
                    self.f(col, "NSGrid_trailingPadding", 0.0);
                    self.t(col, "NSGrid_hidden", true);
                }
                self.r(cell, "NSGrid_owningColumn", cols[&col_id]);
                self.nil(cell, "NSGrid_mergeHead");
                for k in ["NSGrid_xPlacement", "NSGrid_yPlacement", "NSGrid_alignment"] {
                    self.i8(cell, k, 0);
                }
                let Some(sub) = c.find("*[@key='contentView']").and_then(|x| self.get(x.get("id"))) else { fail!("<gridCell> without a built contentView") };
                self.r(cell, "NSGrid_content", sub);
            }
        }
        let clarr = self.arr("NSMutableArray");
        let mut col_objs = vec![];
        for c in &col_els {
            let Some(&x) = cols.get(&key(c.get("id"))) else { fail!("gridColumn {:?} holds no cell", c.get("id")) };
            self.push(clarr, x);
            col_objs.push(x);
        }
        self.r(o, "NSGrid_columns", clarr);
        self.grids.insert(key(el.get("id")), (rows, col_objs, cells));
        Ok(())
    }

    /// <visualEffectView>: an NSView-like shell, blending mode, state, material
    fn effect_view(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let o = self.o("NSVisualEffectView");
        self.head(o, el, sup);
        self.set(el.get("id"), o);
        let mut keys = vec![Pr::P(o, parent)];
        if let Some(s) = el.find("subviews") {
            self.add_subviews(&s.kids.iter().collect::<Vec<_>>(), o, None, &mut keys)?;
        }
        let zero = el.find("rect[@key='frame']").is_none_or(|r| matches!(r.get("x").unwrap_or("0"), "0" | "0.0") && matches!(r.get("y").unwrap_or("0"), "0" | "0.0"));
        self.frame(o, el, zero)?;
        if let Some(s) = sup {
            self.r(o, "NSSuperview", s);
        }
        self.layer_and_translate(el, o);
        let cons = self.cons(el, o, Reuse::Any, &mut Guides::new(), &HashMap::new())?;
        keys.extend(cons.iter().map(|&c| Pr::P(c, Some(o))));
        self.ib_tail(o);
        let Some(blend) = look(&[("behindWindow", 0), ("withinWindow", 1)], el.get("blendingMode")) else { fail!("visualEffectView blendingMode {:?} not probed", el.get("blendingMode")) };
        self.i8(o, "NSVisualEffectViewBlendingMode", blend);
        if let Some(s) = look(&[("followsWindowActiveState", 0), ("active", 1), ("inactive", 2)], el.get("state")) {
            self.i8(o, "NSVisualEffectViewState", s);
        }
        self.nil(o, "NSVisualEffectViewMaskImage");
        const MATERIALS: &str = "titlebar=3,menu=4,headerView=5,sheet=6,windowBackground=7,hudWindow=8,fullScreenUI=9,popover=10,sidebar=11,mediumLight=12,underPageBackground=13";
        let Some(mat) = el.get("material").and_then(|m| super::super::xib::num(MATERIALS, m)) else { fail!("visualEffectView material {:?} not probed", el.get("material")) };
        self.i8(o, "NSVisualEffectViewMaterial", mat);
        self.i8(o, "IBVisualEffectViewExternalMaterial", mat);
        self.i8(o, "IBVisualEffectViewAppearanceType", 0);
        Ok((o, keys))
    }

    /// NSViewIsLayerTreeHost (wantsLayer), NSViewWantsBestResolutionOpenGLSurface, NSDoNotTranslateAutoresizingMask
    fn layer_and_translate(&mut self, el: &El, o: Id) {
        if el.get("wantsLayer") == Some("YES") {
            self.t(o, "NSViewIsLayerTreeHost", false);
        }
        self.best_and_translate(el, o);
    }

    pub(super) fn best_and_translate(&mut self, el: &El, o: Id) {
        self.t(o, "NSViewWantsBestResolutionOpenGLSurface", false);
        if translates(el) {
            self.t(o, "NSDoNotTranslateAutoresizingMask", false);
        }
    }

    /// The NSControl keys every control ends with
    pub(super) fn control_keys(&mut self, o: Id, refuses: bool, single_line: bool, align: i64, lb: i64) {
        self.t(o, "NSControlContinuous", true);
        self.t(o, "NSControlRefusesFirstResponder", refuses);
        self.t(o, "NSControlUsesSingleLineMode", single_line);
        self.i8(o, "NSControlTextAlignment", align);
        self.i8(o, "NSControlLineBreakMode", lb);
    }

    // ---------------------------------------------------------------------------------------------- text fields

    /// <textField> / <secureTextField> (NSClassSwapper with a customClass) with its cell
    fn field(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let secure = el.tag == "secureTextField";
        let plain = if secure { "NSSecureTextField" } else { "NSTextField" };
        let custom = el.get("customClass").is_some_and(|c| !c.is_empty());
        let o = self.o(if custom { "NSClassSwapper" } else { plain });
        if custom {
            self.swapper_names(o, el, plain)?;
        }
        self.head(o, el, sup);
        let f = frame_rect(el, "frame")?;
        self.s(o, "NSFrame", &f);
        let Some(s) = sup else { fail!("a text field without a superview") };
        self.r(o, "NSSuperview", s);
        self.layer_and_translate(el, o);
        // the constraints precede the priority strings on text fields
        let cons = self.cons_fresh(el, o)?;
        self.hug_keys(el, o)?;
        self.ib_tail(o);
        self.t(o, "NSEnabled", false);
        let cell_el = el.find("textFieldCell[@key='cell']").or_else(|| el.find("secureTextFieldCell[@key='cell']"));
        let Some(cell_el) = cell_el else { fail!("<textField> without textFieldCell") };
        let cell = self.text_cell(cell_el, o, cell_el.get("id"), if secure { "NSSecureTextFieldCell" } else { "NSTextFieldCell" }, true)?;
        if let Some(loc) = el.find("allowedInputSourceLocales").or_else(|| cell_el.find("allowedInputSourceLocales")) {
            let larr = self.arr("NSArray");
            for s in loc.findall("string") {
                self.push_s(larr, s.text.as_deref().unwrap_or(""));
            }
            self.r(cell, "NSAllowedInputLocales", larr);
        }
        if el.get("textCompletion") == Some("NO") {
            self.t(cell, "NSAutomaticTextCompletionDisabled", false);
        }
        self.r(o, "NSCell", cell);
        let ck = cell_key(el.get("id"))?;
        self.set(Some(&ck), cell);
        let ca = |k: &str| cell_el.get(k);
        self.t(
            o,
            "NSAllowsLogicalLayoutDirection",
            !self.localize && (el.has("horizontalHuggingPriority") || ca("scrollable") == Some("YES") || (ca("selectable") == Some("YES") && !el.has("editable"))),
        );
        if el.get("allowsExpansionToolTips").is_some_and(|v| !v.is_empty()) {
            self.t(o, "NSControlAllowsExpansionToolTips", el.get("allowsExpansionToolTips") != Some("YES"));
        }
        self.i8(o, "NSControlSize", if ca("controlSize") == Some("small") { 1 } else { 0 });
        let align = ca("alignment").unwrap_or("natural");
        let Some(a) = look(&CONTROL_ALIGN, Some(align)) else { fail!("alignment {align} not probed") };
        let (lb, _) = line_break(ca("lineBreakMode").unwrap_or("wordWrap"))?;
        self.control_keys(o, true, ca("usesSingleLineMode") != Some("YES"), a, lb);
        self.v(o, "NSControlWritingDirection", Val::I64(-1));
        self.i8(o, "NSControlSendActionMask", 4);
        self.i8(o, "NSTextFieldAlignmentRectInsetsVersion", 2);
        if self.proto {
            self.i8(o, "NSTextFieldLineBreakStrategyVersion", 2);
            self.v(o, "NSLineBreakStrategy", fit(65535));
        }
        if let Some(t) = el.get("contentType").filter(|t| !t.is_empty()) {
            self.s(o, "NSTextContentType", t);
        }
        self.t(o, "NSAllowsWritingTools", secure);
        self.t(o, "NSTextFieldAllowsWritingToolsAffordance", true);
        self.t(o, "NS.resolvesNaturalAlignmentWithBaseWritingDirection", true);
        self.set(el.get("id"), o);
        let cell = self.at(Some(&ck))?;
        let mut pairs = vec![Pr::P(o, parent), Pr::P(cell, Some(o))];
        if let Some(f) = cell_el.find("numberFormatter[@key='formatter']").and_then(|f| self.get(f.get("id"))) {
            pairs.push(Pr::P(f, Some(cell)));
        }
        pairs.extend(cons.iter().map(|&c| Pr::P(c, Some(o))));
        Ok((o, pairs))
    }

    /// A <textFieldCell>: NSCellFlags / NSCellFlags2 from the probe matrix; FORMATTERS: register a formatter's id
    fn text_cell(&mut self, el: &El, control: Id, owner: Option<&str>, cls: &'static str, formatters: bool) -> R<Id> {
        let o = self.o(cls);
        let Some(align) = look(&TEXT_ALIGN, Some(el.get("alignment").unwrap_or("natural"))) else { fail!("alignment {:?} not probed", el.get("alignment")) };
        let lb = el.get("lineBreakMode").unwrap_or("wordWrap");
        let (_, lb_bits) = line_break(lb)?;
        let yes = |k: &str| el.get(k) == Some("YES");
        let mut flags: i64 = 0x400_0000;
        let mut flags2 = align << 26 | lb_bits;
        if el.get("controlSize") == Some("small") {
            flags2 |= 0x20000;
        }
        if lb != "wordWrap" {
            flags |= 0x40;
        }
        if yes("scrollable") {
            flags |= 0x10_0000;
        }
        if yes("selectable") {
            flags |= 0x20_0001;
        }
        if el.get("allowsUndo") == Some("NO") {
            flags2 |= 0x1000;
        }
        if yes("sendsActionOnEndEditing") {
            flags2 |= 0x40_0000;
        }
        if yes("usesSingleLineMode") {
            flags2 |= 0x40;
        }
        if yes("editable") {
            flags |= 0x1040_0000;
            if el.get("state") == Some("on") {
                flags |= 0x8000_0000;
            }
            // the 0x400 flags2 bit joins editable only when the cell is also scrollable
            if yes("scrollable") {
                flags2 |= 0x400;
            }
        } else if el.has("editable") {
            flags |= 0x40_0000;
        }
        self.v(o, "NSCellFlags", if flags > 0x7FFF_FFFF { Val::I64(flags - 0x1_0000_0000) } else { Val::I32(flags) });
        self.v(o, "NSCellFlags2", Val::I32(i32s(flags2)));
        let fmt_el = el.find("numberFormatter[@key='formatter']");
        // formatter cells drop NSContents; plain cells archive it even when empty
        if fmt_el.is_none() {
            let title = el.get("title").or_else(|| el.find("string[@key='title']").and_then(|t| t.text.as_deref()).filter(|t| !t.is_empty())).unwrap_or("");
            let t = self.title(Some(owner.unwrap_or("")), Some(title))?;
            self.r(o, "NSContents", t);
        }
        let Some(fd) = el.find("font[@key='font']") else { fail!("<textFieldCell> without <font>") };
        let f = self.font(fd, true)?;
        self.r(o, "NSSupport", f);
        if let Some(fe) = fmt_el {
            let f = self.number_formatter(fe)?;
            if formatters && fe.get("id").is_some_and(|i| !i.is_empty()) {
                self.set(fe.get("id"), f);
            }
            self.r(o, "NSFormatter", f);
        }
        if let Some(ph) = el.get("placeholderString") {
            let p = self.loc(Some(el.get("id").unwrap_or("")), Some(ph), ".placeholderString")?;
            self.r(o, "NSPlaceholderString", p);
        }
        self.r(o, "NSControlView", control);
        for (k, store) in [("backgroundColor", "NSBackgroundColor"), ("textColor", "NSTextColor")] {
            let Some(c) = el.find(&format!("color[@key='{k}']")) else { fail!("<textFieldCell> without {k} color") };
            if c.get("catalog") != Some("System") {
                fail!("{k} color without catalog=System");
            }
            if k == "backgroundColor" && el.has("drawsBackground") {
                self.t(o, "NSDrawsBackground", el.get("drawsBackground") != Some("YES"));
            }
            let name = if k == "textColor" && c.get("name") == Some("textColor") { Some("controlTextColor") } else { c.get("name") };
            let col = self.catalog_color(Some("System"), name)?;
            self.r(o, store, col);
        }
        Ok(o)
    }

    /// <numberFormatter>: Apple's fixed decimal template; behavior, style, width and digits follow the xib
    fn number_formatter(&mut self, el: &El) -> R<Id> {
        if el.get("numberStyle").unwrap_or("decimal") != "decimal" || el.get("formatterBehavior").unwrap_or("default10_4") != "default10_4" {
            fail!("numberFormatter style / behavior not probed");
        }
        let int_or = |k: &str, d: i64| el.get(k).map_or(Ok(d), |v| int(Some(v)));
        let maxfrac = int_or("maximumFractionDigits", 3)?;
        let fmt = format!("#,##0{}", if maxfrac != 0 { format!(".{}", "#".repeat(maxfrac.max(0) as usize)) } else { String::new() });
        let o = self.o("NSNumberFormatter");
        let d = self.arr("NSMutableDictionary");
        enum V {
            B(bool),
            I(i64),
            S(&'static str),
        }
        let entries = [
            ("allowsFloats", V::B(false)),
            ("alwaysShowsDecimalSeparator", V::B(true)),
            ("formatWidth", V::I(int_or("formatWidth", -1)?)),
            ("formatterBehavior", V::I(1040)),
            ("generatesDecimalNumbers", V::B(true)),
            ("groupingSize", V::I(3)),
            ("lenient", V::B(true)),
            ("maximumFractionDigits", V::I(maxfrac)),
            ("maximumIntegerDigits", V::I(int_or("maximumIntegerDigits", 2000000000)?)),
            ("minimumFractionDigits", V::I(int_or("minimumFractionDigits", 0)?)),
            ("minimumIntegerDigits", V::I(int_or("minimumIntegerDigits", 1)?)),
            ("negativeInfinitySymbol", V::S("-\u{221e}")),
            ("nilSymbol", V::S("")),
            ("numberStyle", V::I(1)),
            ("paddingPosition", V::I(0)),
            ("positiveInfinitySymbol", V::S("+\u{221e}")),
            ("roundingMode", V::I(4)),
            ("secondaryGroupingSize", V::I(0)),
            ("usesGroupingSeparator", V::B(false)),
        ];
        for (k, v) in entries {
            self.push_s(d, k);
            let x = match v {
                V::S(s) => self.b.string(s),
                V::I(i) => self.number(fit(i)),
                V::B(b) => self
                    .pooled(Some(format!("bool:b:{b}")), |m| {
                        let n = m.o("NSNumber");
                        m.t(n, "NS.boolval", b);
                        Ok(n)
                    })
                    .unwrap(),
            };
            self.push(d, x);
        }
        self.r(o, "NS.attributes", d);
        self.s(o, "NS.positiveformat", &fmt);
        self.s(o, "NS.negativeformat", &fmt);
        for k in ["NS.positiveattrs", "NS.negativeattrs", "NS.zero"] {
            self.nil(o, k);
        }
        let nil = self.o("NSAttributedString");
        self.s(nil, "NSString", "");
        self.r(o, "NS.nil", nil);
        let nan = self.o("NSAttributedString");
        self.s(nan, "NSString", "NaN");
        let na = self.arr("NSDictionary");
        self.r(nan, "NSAttributes", na);
        self.r(o, "NS.nan", nan);
        let ph = self.o("NSDecimalNumberPlaceholder");
        self.i8(ph, "NS.exponent", 0);
        self.i8(ph, "NS.length", 0);
        self.t(ph, "NS.negative", false);
        self.t(ph, "NS.compact", true);
        self.i8(ph, "NS.mantissa.bo", 1);
        self.v(ph, "NS.mantissa", Val::Data(vec![0; 16]));
        self.r(o, "NS.min", ph);
        self.r(o, "NS.max", ph);
        let rh = self.o("NSDecimalNumberHandler");
        self.i8(rh, "NS.roundingmode", 3);
        for k in ["NS.raise.overflow", "NS.raise.underflow", "NS.raise.dividebyzero"] {
            self.t(rh, k, false);
        }
        self.r(o, "NS.rounding", rh);
        self.s(o, "NS.decimal", ".");
        self.s(o, "NS.thousand", ",");
        for k in ["NS.hasthousands", "NS.localized", "NS.allowsfloats"] {
            self.t(o, k, false);
        }
        Ok(o)
    }

    // -------------------------------------------------------------------------------------------------- buttons

    fn button(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let o = self.o("NSButton");
        self.head(o, el, sup);
        self.set(el.get("id"), o);
        if el.find("subviews").is_some() {
            fail!("<button> with subviews not probed");
        }
        let f = frame_rect(el, "frame")?;
        self.s(o, "NSFrame", &f);
        if let Some(s) = sup {
            self.r(o, "NSSuperview", s);
        }
        self.best_and_translate(el, o);
        let cons = self.cons_fresh(el, o)?;
        let Some(cell_el) = el.find("buttonCell[@key='cell']") else { fail!("<button> without buttonCell") };
        let btype = cell_el.get("type").unwrap_or("momentaryPushIn");
        // hugging: help writes when off (750, 750); check, radio, bevel, smallSquare, roundRect whenever an attribute
        // is there; the push family when off (250, 750)
        let (h, v) = (el.get("horizontalHuggingPriority"), el.get("verticalHuggingPriority"));
        let need = match btype {
            "help" => differs(h, "750") || differs(v, "750"),
            "check" | "radio" | "bevel" | "smallSquare" | "roundRect" => h.is_some() || v.is_some(),
            _ => differs(h, "250") || differs(v, "750"),
        };
        if need {
            let p = pair(h, 250.0, v, 750.0)?;
            self.s(o, "NSHuggingPriority", &p);
        }
        self.compression_keys(el, o)?;
        self.ib_tail(o);
        self.t(o, "NSEnabled", false);
        let cell = self.button_cell(cell_el, o)?;
        self.r(o, "NSCell", cell);
        let ck = cell_key(el.get("id"))?;
        self.set(Some(&ck), cell);
        self.set(cell_el.get("id"), cell);
        if let Some(tint) = el.find("color[@key='contentTintColor']") {
            // on the cell: a System catalog color or a <namedColor> resource
            let c = match (tint.get("catalog"), tint.get("name")) {
                (Some("System"), n) => self.catalog_color(Some("System"), n)?,
                (None, Some(n)) if self.named.contains_key(n) => self.named_color(n)?,
                (c, _) => fail!("contentTintColor {c:?} not probed"),
            };
            self.r(cell, "NSContentTintColor", c);
        }
        self.t(o, "NSAllowsLogicalLayoutDirection", !self.localize);
        self.i8(o, "NSControlSize", 0);
        if cell_el.get("controlSize") == Some("large") {
            self.large(o);
        }
        let align = cell_el.get("alignment").unwrap_or(if matches!(btype, "check" | "radio") { "natural" } else { "center" });
        let Some(a) = look(&CONTROL_ALIGN, Some(align)) else { fail!("alignment {align} not probed") };
        let (lb, _) = line_break(cell_el.get("lineBreakMode").unwrap_or("wordWrap"))?;
        self.control_keys(o, true, cell_el.get("usesSingleLineMode") != Some("YES"), a, lb);
        self.v(o, "NSControlWritingDirection", Val::I64(-1));
        self.i8(o, "NSControlSendActionMask", 4);
        self.nil(o, "IBNSShadowedSymbolConfiguration");
        let mut pairs = vec![Pr::P(o, parent)];
        pairs.extend(cons.iter().map(|&c| Pr::P(c, Some(o))));
        pairs.push(Pr::P(cell, Some(o)));
        Ok((o, pairs))
    }

    fn large(&mut self, o: Id) {
        self.i8(o, "NSControlSize2", 3);
        self.t(o, "NSControlSizeExtraLarge", true);
    }

    fn button_cell(&mut self, el: &El, control: Id) -> R<Id> {
        let o = self.o("NSButtonCell");
        let btype = el.get("type").unwrap_or("momentaryPushIn");
        let mut flags: i64 = if el.get("state") == Some("on") { 0x8400_0000 } else { 0x400_0000 };
        let image = el.get("image");
        let flags2 = if matches!(btype, "check" | "radio") {
            if !matches!(el.get("state"), None | Some("on")) {
                fail!("button state {:?} not probed", el.get("state"));
            }
            look(&TEXT_ALIGN, Some(el.get("alignment").unwrap_or("natural"))).map(|a| a << 26)
        } else if btype == "smallSquare" && image.is_some_and(|i| !i.is_empty()) {
            // pinned words (enabled=NO is confounded with imagePosition in the corpus)
            flags = if el.get("imagePosition") == Some("overlaps") { -1543503808 } else { -2080374720 };
            Some(134219776)
        } else {
            look(&TEXT_ALIGN, Some(el.get("alignment").unwrap_or("center"))).map(|a| a << 26)
        };
        let Some(flags2) = flags2 else { fail!("alignment {:?} not probed", el.get("alignment")) };
        self.v(o, "NSCellFlags", fit(i32s(flags)));
        self.v(o, "NSCellFlags2", fit(i32s(flags2)));
        if el.get("controlSize") == Some("large") {
            self.large(o);
        }
        let t = self.title(Some(el.get("id").unwrap_or("")), Some(el.get("title").unwrap_or("")))?;
        self.r(o, "NSContents", t);
        // font-less cells archive the plain system font; the appearance font drops NSFontUsesAppearanceFontSize
        let f = match el.find("font[@key='font']") {
            Some(fd) => self.font(fd, false)?,
            None => self.system_font(13.0, 1044),
        };
        self.r(o, "NSSupport", f);
        self.r(o, "NSControlView", control);
        let Some(aux) = look(&BUTTON_TYPE, Some(btype)) else { fail!("button type {btype} not probed") };
        let beh: Vec<&str> = el.find("behavior[@key='behavior']").map(|b| b.attrs.iter().filter(|(k, v)| v == "YES" && k != "key").map(|(k, _)| k.as_str()).collect()).unwrap_or_default();
        let bezel = el.get("bezelStyle").unwrap_or("rounded");
        let Some(bz) = look(&BEZEL_STYLE, Some(bezel)) else { fail!("bezelStyle {bezel} not probed") };
        let Some(&(.., bf, bf2)) = BUTTON_BEHAVIOR.iter().find(|b| b.0 == beh.as_slice() && b.1 == btype && b.2 == bezel && b.3 == el.get("imagePosition") && b.4 == image.is_some()) else {
            fail!("button {beh:?}/{btype}/{bezel} img={:?} not probed", el.get("imagePosition"))
        };
        self.v(o, "NSButtonFlags", fit(i32s(bf)));
        self.v(o, "NSButtonFlags2", fit(bf2));
        self.i8(o, "NSBezelStyle", bz);
        if let Some(i) = image.filter(|i| !i.is_empty()) {
            let img = self.image(i)?;
            self.r(o, "NSNormalImage", img);
        }
        if matches!(btype, "check" | "radio") {
            // check -> NSSwitch, radio -> NSRadioButton; one object for same-named cells
            let name = if btype == "check" { "NSSwitch" } else { "NSRadioButton" };
            let src = self.pooled(Some(format!("imgsrc:{name}")), |m| {
                let s = m.o("NSButtonImageSource");
                m.s(s, "NSImageName", name);
                Ok(s)
            })?;
            self.r(o, "NSAlternateImage", src);
        }
        self.s(o, "NSAlternateContents", "");
        let k = self.key_equivalent(el)?;
        self.r(o, "NSKeyEquivalent", k);
        self.periodic(o, aux);
        Ok(o)
    }

    fn periodic(&mut self, o: Id, aux: i64) {
        self.v(o, "NSPeriodicDelay", Val::I16(400));
        self.i8(o, "NSPeriodicInterval", 75);
        self.i8(o, "NSAuxButtonType", aux);
    }

    /// A <string key="keyEquivalent"> (base64-UTF8 decoded) as its own NSString; none: the pooled empty string
    fn key_equivalent(&mut self, cell: &El) -> R<Id> {
        let text = cell.find("string[@key='keyEquivalent']").and_then(|s| s.text.as_deref().map(|t| (s, t.trim()))).filter(|(_, t)| !t.is_empty());
        let Some((s, t)) = text else { return Ok(self.b.string("")) };
        let raw = if s.get("base64-UTF8") == Some("YES") { b64(&format!("{t}{}", "=".repeat((4 - t.chars().count() % 4) % 4)))? } else { t.as_bytes().to_vec() };
        let o = self.o("NSString");
        self.v(o, "NS.bytes", Val::Data(raw));
        Ok(o)
    }

    /// <stepper> with its NSStepperCell (the view keys archive a fresh NSStepper's defaults)
    fn stepper(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let o = self.o("NSStepper");
        self.head(o, el, sup);
        self.set(el.get("id"), o);
        let f = frame_rect(el, "frame")?;
        self.s(o, "NSFrame", &f);
        if let Some(s) = sup {
            self.r(o, "NSSuperview", s);
        }
        self.best_and_translate(el, o);
        let cons = self.cons_fresh(el, o)?;
        let Some(cell_el) = el.find("stepperCell[@key='cell']") else { fail!("<stepper> without stepperCell") };
        self.ib_tail(o);
        self.t(o, "NSEnabled", false);
        let cell = self.o("NSStepperCell");
        let align = cell_el.get("alignment").unwrap_or("left");
        let (Some(a), Some(ta)) = (look(&CONTROL_ALIGN, Some(align)), look(&TEXT_ALIGN, Some(align))) else { fail!("alignment {align} not probed") };
        self.v(cell, "NSCellFlags", fit(786464));
        self.v(cell, "NSCellFlags2", fit(i32s(ta << 26)));
        self.r(cell, "NSControlView", o);
        let ck = cell_key(el.get("id"))?;
        self.set(Some(&ck), cell);
        self.set(cell_el.get("id"), cell);
        for (k, store) in [("minValue", "NSMinValue"), ("maxValue", "NSMaxValue")] {
            if let Some(v) = cell_el.get(k) {
                self.f(cell, store, num(Some(v))?);
            }
        }
        let inc = num_or(cell_el.get("increment"), 1.0)?;
        self.f(cell, "NSIncrement", inc);
        self.t(cell, "NSAutorepeat", cell_el.get("autorepeat") != Some("YES"));
        self.r(o, "NSCell", cell);
        self.t(o, "NSAllowsLogicalLayoutDirection", !self.localize);
        self.i8(o, "NSControlSize", 0);
        // the view's continuous state (default NO), not the cell attribute
        self.t(o, "NSControlContinuous", false);
        self.t(o, "NSControlRefusesFirstResponder", true);
        self.t(o, "NSControlUsesSingleLineMode", true);
        self.i8(o, "NSControlTextAlignment", a);
        self.i8(o, "NSControlLineBreakMode", 0);
        self.v(o, "NSControlWritingDirection", Val::I64(-1));
        self.v(o, "NSControlSendActionMask", fit(65538));
        for k in ["NSStepperMinValue", "NSStepperMaxValue", "NSStepperIncrement"] {
            self.f(o, k, 0.0);
        }
        self.t(o, "NSStepperWraps", true);
        self.t(o, "NSStepperAutorepeat", true);
        let mut pairs = vec![Pr::P(o, parent)];
        pairs.extend(cons.iter().map(|&c| Pr::P(c, Some(o))));
        pairs.push(Pr::P(cell, Some(o)));
        Ok((o, pairs))
    }

    // ------------------------------------------------------------------------------------------------- pop-ups

    fn popup(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let o = self.o("NSPopUpButton");
        self.head(o, el, sup);
        self.set(el.get("id"), o);
        let f = frame_rect(el, "frame")?;
        self.s(o, "NSFrame", &f);
        if let Some(s) = sup {
            self.r(o, "NSSuperview", s);
        }
        self.best_and_translate(el, o);
        self.cons(el, o, Reuse::Truthy, &mut Guides::new(), &HashMap::new())?;
        let (h, v) = (el.get("horizontalHuggingPriority"), el.get("verticalHuggingPriority"));
        if differs(h, "750") || differs(v, "750") {
            let p = pair(h, 750.0, v, 750.0)?;
            self.s(o, "NSHuggingPriority", &p);
        }
        self.ib_tail(o);
        self.t(o, "NSEnabled", false);
        let Some(cell_el) = el.find("popUpButtonCell[@key='cell']") else { fail!("<popUpButton> without popUpButtonCell") };
        let cell = self.popup_cell(cell_el, o)?;
        self.r(o, "NSCell", cell);
        self.set(cell_el.get("id"), cell);
        let ck = cell_key(el.get("id"))?;
        self.set(Some(&ck), cell);
        self.t(o, "NSAllowsLogicalLayoutDirection", !self.localize);
        self.i8(o, "NSControlSize", 0);
        let align = cell_el.get("alignment").unwrap_or("left");
        let Some(a) = look(&CONTROL_ALIGN, Some(align)) else { fail!("alignment {align} not probed") };
        let (lb, _) = line_break(cell_el.get("lineBreakMode").unwrap_or("wordWrap"))?;
        self.control_keys(o, true, cell_el.get("usesSingleLineMode") != Some("YES"), a, lb);
        self.v(o, "NSControlWritingDirection", Val::I64(-1));
        self.i8(o, "NSControlSendActionMask", 4);
        self.nil(o, "IBNSShadowedSymbolConfiguration");
        Ok((o, vec![Pr::P(o, parent), Pr::P(cell, Some(o))]))
    }

    fn popup_cell(&mut self, el: &'a El, control: Id) -> R<Id> {
        let o = self.o("NSPopUpButtonCell");
        let ptype = el.get("type").unwrap_or("push");
        let Some((cf, bf, bf2, bezel, aux)) = look(&POPUP_CELL, Some(ptype)) else { fail!("popUpButtonCell type {ptype} not probed") };
        self.v(o, "NSCellFlags", Val::I32(i32s(cf)));
        let (_, lb) = line_break(el.get("lineBreakMode").unwrap_or("wordWrap"))?;
        let a = match el.get("alignment") {
            Some(a) => look(&TEXT_ALIGN, Some(a)).map_or_else(|| no(format!("alignment {a} not probed")), |x| Ok(x << 26))?,
            None => 0,
        };
        self.v(o, "NSCellFlags2", fit(a | lb));
        let Some(menu_el) = el.find("menu[@key='menu']") else { fail!("<popUpButtonCell> without menu") };
        let items = match menu_el.find("items") {
            Some(i) if !i.kids.is_empty() => &i.kids,
            _ => fail!("<menu> without items"),
        };
        let sel_at = items.iter().position(|m| m.get("id") == el.get("selectedItem")).unwrap_or(0);
        let sel_el = &items[sel_at];
        // a plain string, even in .lproj outputs
        self.s(o, "NSContents", sel_el.get("title").unwrap_or(""));
        let Some(fd) = el.find("font[@key='font']") else { fail!("<popUpButtonCell> without <font>") };
        let f = self.font(fd, true)?;
        self.r(o, "NSSupport", f);
        self.r(o, "NSControlView", control);
        self.v(o, "NSButtonFlags", fit(i32s(bf)));
        self.v(o, "NSButtonFlags2", fit(bf2));
        self.i8(o, "NSBezelStyle", bezel);
        self.s(o, "NSAlternateContents", "");
        self.s(o, "NSKeyEquivalent", "");
        self.periodic(o, aux);
        let late = self.late();
        let sel = self.popup_item(sel_el, late, o)?;
        self.r(o, "NSMenuItem", sel);
        self.t(o, "NSMenuItemRespectAlignment", false);
        let menu = self.o("NSMenu");
        self.fill(late, menu);
        self.r(o, "NSMenu", menu);
        self.set(menu_el.get("id"), menu);
        self.set(sel_el.get("id"), sel);
        if el.has("pullsDown") {
            self.v(o, "NSSelectedIndex", fit(-1));
            self.t(o, "NSPullDown", false);
        } else if sel_at != 0 {
            self.v(o, "NSSelectedIndex", fit(sel_at as i64));
        }
        self.i8(o, "NSPreferredEdge", 1);
        self.t(o, "NSUsesItemFromMenu", false);
        self.t(o, "NSAltersState", false);
        self.i8(o, "NSArrowPosition", 2);
        self.s(menu, "NSTitle", "");
        let iarr = self.arr("NSMutableArray");
        self.r(menu, "NSMenuItems", iarr);
        for (i, m) in items.iter().enumerate() {
            if i == sel_at {
                self.push(iarr, sel);
                continue;
            }
            let item = self.popup_item(m, menu, o)?;
            self.set(m.get("id"), item);
            self.push(iarr, item);
        }
        Ok(o)
    }

    /// A pop-up menu's item (target: the cell)
    fn popup_item(&mut self, el: &El, menu: Id, cell: Id) -> R<Id> {
        let o = self.o("NSMenuItem");
        self.r(o, "NSMenu", menu);
        let sep = el.get("isSeparatorItem") == Some("YES");
        if sep {
            // false flags on separators, as Apple's
            self.t(o, "NSIsDisabled", false);
            self.t(o, "NSIsSeparator", false);
        }
        if el.get("hidden") == Some("YES") {
            self.t(o, "NSIsHidden", false);
        }
        self.item_title(o, el, sep, Some(el.get("id").unwrap_or("")))?;
        self.s(o, "NSKeyEquiv", "");
        // the empty modifierMask element drops the key; separators never carry it
        match el.find("modifierMask[@key='keyEquivalentModifierMask']") {
            None if !sep => self.v(o, "NSKeyEquivModMask", Val::I32(1048576)),
            m => {
                let bits: Vec<i64> = MENU_MOD_BITS.iter().filter(|(n, _)| m.is_some_and(|m| m.get(n) == Some("YES"))).map(|(_, b)| *b).collect();
                if !bits.is_empty() {
                    self.v(o, "NSKeyEquivModMask", Val::I32(1048576 + bits.iter().sum::<i64>()));
                }
            }
        }
        self.v(o, "NSMnemonicLoc", Val::I32(2147483647));
        if el.get("state") == Some("on") {
            self.i8(o, "NSState", 1);
        }
        self.state_images(o);
        self.s(o, "NSAction", "_popUpItemAction:");
        self.tag(o, el)?;
        self.r(o, "NSTarget", cell);
        if el.find("attributedString[@key='attributedTitle']").is_some() {
            let at = self.o("NSAttributedString");
            self.s(at, "NSString", "");
            self.r(o, "NSAttributedTitle", at);
        }
        self.t(o, "NSHiddenInRepresentation", true);
        Ok(o)
    }

    fn item_title(&mut self, o: Id, el: &El, sep: bool, owner: Option<&str>) -> R<()> {
        self.t(o, "NSAllowsKeyEquivalentLocalization", false);
        self.t(o, "NSAllowsKeyEquivalentMirroring", false);
        if sep {
            self.s(o, "NSTitle", "");
            return Ok(());
        }
        let t = self.title(owner, Some(el.get("title").unwrap_or("")))?;
        self.r(o, "NSTitle", t);
        if let Some(i) = el.get("identifier").filter(|i| !i.is_empty()) {
            self.s(o, "NSMenuItemIdentifier", i);
        }
        Ok(())
    }

    fn state_images(&mut self, o: Id) {
        let on = self.menu_image("NSMenuCheckmark", "{18, 16}");
        self.r(o, "NSOnImage", on);
        let mixed = self.menu_image("NSMenuMixedState", "{18, 4}");
        self.r(o, "NSMixedImage", mixed);
    }

    fn tag(&mut self, o: Id, el: &El) -> R<()> {
        if let Some(t) = el.get("tag") {
            self.v(o, "NSTag", fit32(int(Some(t))?));
        }
        Ok(())
    }

    // --------------------------------------------------------------------------------------------------- menus

    /// A <menu>: title, items (reusing built ones), then NSName after the subtree
    pub(super) fn menu(&mut self, el: &'a El) -> R<Id> {
        let o = self.o("NSMenu");
        self.set(el.get("id"), o);
        match el.get("title").filter(|t| !t.is_empty()) {
            Some(t) => {
                let t = self.title(el.get("id"), Some(t))?;
                self.r(o, "NSTitle", t);
            }
            None => self.s(o, "NSTitle", ""),
        }
        let iarr = self.arr("NSMutableArray");
        self.r(o, "NSMenuItems", iarr);
        for it in el.find("items").map_or(&[][..], |i| &i.kids) {
            let io = match self.get(it.get("id")) {
                Some(x) => x,
                None => self.menu_item(it, o)?,
            };
            self.push(iarr, io);
        }
        if let Some(n) = look(&MENU_SYSTEM_NAME, el.get("systemMenu")) {
            self.s(o, "NSName", n);
        }
        Ok(o)
    }

    /// A <menuItem> with its submenu; PARENT is its menu (or a forward reference)
    pub(super) fn menu_item(&mut self, el: &'a El, parent: Id) -> R<Id> {
        let o = self.o("NSMenuItem");
        self.r(o, "NSMenu", parent);
        if el.get("alternate") == Some("YES") {
            self.t(o, "NSIsAlternate", false);
        }
        let sep = el.get("isSeparatorItem") == Some("YES");
        if sep {
            self.t(o, "NSIsDisabled", false);
            self.t(o, "NSIsSeparator", false);
        }
        self.item_title(o, el, sep, el.get("id"))?;
        let ke = el.get("keyEquivalent").unwrap_or("");
        self.s(o, "NSKeyEquiv", ke);
        if !ke.is_empty() {
            let mut mask = 1048576;
            if let Some(m) = el.find("modifierMask[@key='keyEquivalentModifierMask']") {
                mask += MENU_MOD_BITS.iter().filter(|(n, _)| m.get(n) == Some("YES")).map(|(_, b)| b).sum::<i64>();
                if let Some((n, _)) = m.attrs.iter().find(|(n, v)| v == "YES" && n != "command" && look(&MENU_MOD_BITS, Some(n)).is_none()) {
                    fail!("modifierMask {n} not probed");
                }
            }
            self.v(o, "NSKeyEquivModMask", Val::I32(mask));
        }
        self.v(o, "NSMnemonicLoc", Val::I32(2147483647));
        self.state_images(o);
        self.tag(o, el)?;
        if let Some(sub) = el.find("menu[@key='submenu']") {
            self.s(o, "NSAction", "submenuAction:");
            let sm = self.menu(sub)?;
            self.r(o, "NSTarget", sm);
            self.r(o, "NSSubmenu", sm);
        }
        self.t(o, "NSHiddenInRepresentation", true);
        self.set(el.get("id"), o);
        Ok(o)
    }

    // ---------------------------------------------------------------------------------- images, boxes, progress

    fn image_view(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let o = self.o("NSImageView");
        self.head(o, el, sup);
        self.set(el.get("id"), o);
        let arr = self.arr("NSMutableArray");
        self.r(o, "NSSubviews", arr);
        let dt = self.arr("NSMutableSet");
        for t in DRAG_TYPES {
            self.push_s(dt, t);
        }
        self.r(o, "NSDragTypes", dt);
        let f = frame_rect(el, "frame")?;
        self.s(o, "NSFrame", &f);
        if let Some(s) = sup {
            self.r(o, "NSSuperview", s);
        }
        self.best_and_translate(el, o);
        let cons = self.cons_fresh(el, o)?;
        let (h, v) = (el.get("horizontalHuggingPriority"), el.get("verticalHuggingPriority"));
        if differs(h, "250") || differs(v, "750") {
            let p = pair(h, 250.0, v, 750.0)?;
            self.s(o, "NSHuggingPriority", &p);
        }
        self.ib_tail(o);
        self.t(o, "NSEnabled", false);
        let Some(cell_el) = el.find("imageCell[@key='cell']") else { fail!("<imageView> without imageCell") };
        let cell = self.o("NSImageCell");
        self.v(cell, "NSCellFlags", fit(0));
        self.v(cell, "NSCellFlags2", Val::I32(33554432));
        // imageless cells drop NSContents
        if let Some(i) = cell_el.get("image") {
            let img = self.image(i)?;
            self.r(cell, "NSContents", img);
        }
        self.r(cell, "NSControlView", o);
        let scale = cell_el.get("imageScaling").unwrap_or("proportionallyDown");
        let Some(sc) = look(&[("proportionallyDown", 0), ("proportionallyUpOrDown", 3)], Some(scale)) else { fail!("imageScaling {scale} not probed") };
        self.i8(cell, "NSAlign", 0);
        self.i8(cell, "NSScale", sc);
        self.i8(cell, "NSStyle", 0);
        self.t(cell, "NSAnimates", true);
        self.v(cell, "NSImageAnimation", fit(-1));
        self.r(o, "NSCell", cell);
        let ck = cell_key(el.get("id"))?;
        self.set(Some(&ck), cell);
        self.set(cell_el.get("id"), cell);
        self.t(o, "NSAllowsLogicalLayoutDirection", !self.localize);
        self.i8(o, "NSControlSize", 0);
        self.control_keys(o, false, true, 0, 0);
        self.v(o, "NSControlWritingDirection", Val::I64(-1));
        self.i8(o, "NSControlSendActionMask", 4);
        self.t(o, "NSEditable", cell_el.get("editable") != Some("YES"));
        self.i8(o, "NSImageViewPlaceholderPrecedence", 0);
        self.nil(o, "IBNSShadowedSymbolConfiguration");
        let mut pairs = vec![Pr::P(o, parent), Pr::P(cell, Some(o))];
        pairs.extend(cons.iter().map(|&c| Pr::P(c, Some(o))));
        Ok((o, pairs))
    }

    /// <box boxType="separator">: NSBox with the default Title cell
    fn boxed(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        if el.get("boxType").unwrap_or("primary") != "separator" {
            fail!("boxType {:?} not probed", el.get("boxType"));
        }
        let o = self.o("NSBox");
        self.head(o, el, sup);
        self.set(el.get("id"), o);
        let arr = self.arr("NSMutableArray");
        self.r(o, "NSSubviews", arr);
        self.small_frame(el, o, sup)?;
        self.best_and_translate(el, o);
        self.cons_fresh(el, o)?;
        let p = pair(el.get("horizontalHuggingPriority"), 250.0, el.get("verticalHuggingPriority"), 750.0)?;
        self.s(o, "NSHuggingPriority", &p);
        self.ib_tail(o);
        self.s(o, "NSOffsets", "{5, 5}");
        let tc = self.o("NSTextFieldCell");
        self.v(tc, "NSCellFlags", Val::I32(67108864));
        self.v(tc, "NSCellFlags2", Val::I32(134217728));
        self.s(tc, "NSContents", el.get("title").filter(|t| !t.is_empty()).unwrap_or("Title"));
        let f = self.system_font(11.0, 3100);
        self.r(tc, "NSSupport", f);
        self.nil(tc, "NSControlView");
        let bg = self.catalog_color(Some("System"), Some("textBackgroundColor"))?;
        self.r(tc, "NSBackgroundColor", bg);
        let fg = self.catalog_color(Some("System"), Some("labelColor"))?;
        self.r(tc, "NSTextColor", fg);
        self.r(o, "NSTitleCell", tc);
        self.i8(o, "NSBorderType", 3);
        self.i8(o, "NSBoxType", 2);
        self.i8(o, "NSTitlePosition", 2);
        self.t(o, "NSTransparent", true);
        Ok((o, vec![Pr::P(o, parent)]))
    }

    /// NSFrameSize at a numeric zero origin else NSFrame, then NSSuperview
    pub(super) fn small_frame(&mut self, el: &El, o: Id, sup: Option<Id>) -> R<()> {
        let z = Self::zero_origin(el)?;
        if z {
            let s = size_str(el)?;
            self.s(o, "NSFrameSize", &s);
        } else {
            let s = frame_rect(el, "frame")?;
            self.s(o, "NSFrame", &s);
        }
        if let Some(s) = sup {
            self.r(o, "NSSuperview", s);
        }
        Ok(())
    }

    /// <progressIndicator>: the probed bar and spinning attribute sets
    fn progress(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let a = |k: &str| el.get(k);
        let spinning = a("style").unwrap_or("spinning") == "spinning" && a("indeterminate") == Some("YES") && a("displayedWhenStopped") == Some("NO") && a("controlSize") == Some("small");
        let spi = match a("style").unwrap_or("spinning") {
            "bar" if a("hidden") == Some("YES") && a("maxValue") == Some("100") => 16389,
            "bar" => fail!("bar progressIndicator attribute set not probed"),
            _ if spinning && a("maxValue") == Some("100") && a("hidden").is_none() => 28935,
            // bezeled=NO clears one bit
            _ if spinning && a("bezeled") == Some("NO") && a("hidden") == Some("YES") => 28934,
            s => fail!("progressIndicator style {s} attribute set not probed"),
        };
        let o = self.o("NSProgressIndicator");
        self.head(o, el, sup);
        self.set(el.get("id"), o);
        self.small_frame(el, o, sup)?;
        self.layer_and_translate(el, o);
        self.cons_fresh(el, o)?;
        let p = pair(a("horizontalHuggingPriority"), 250.0, a("verticalHuggingPriority"), 250.0)?;
        self.s(o, "NSHuggingPriority", &p);
        self.ib_tail(o);
        self.v(o, "NSpiFlags", fit(spi));
        let mx = num_or(a("maxValue"), 100.0)?;
        self.f(o, "NSMaxValue", mx);
        Ok((o, vec![Pr::P(o, parent)]))
    }

    // ------------------------------------------------------------------------------------------------ text views

    /// <textView> (swapper with a custom class) with its text container, layout manager and storage
    pub(super) fn text_view(&mut self, el: &El, sup: Option<Id>) -> R<Id> {
        let custom = el.get("customClass").is_some_and(|c| !c.is_empty());
        let o = self.o(if custom { "NSClassSwapper" } else { "NSTextView" });
        if custom {
            self.swapper_names(o, el, "NSTextView")?;
        }
        self.head(o, el, sup);
        let r = el.find("rect[@key='frame']");
        let vert = el.get("verticallyResizable") == Some("YES");
        if vert {
            let Some(r) = r else { fail!("<textView> without a frame") };
            let s = format!("{{{}, {}}}", gs(r.get("width"))?, gs(r.get("height"))?);
            self.s(o, "NSFrameSize", &s);
        } else {
            let s = frame_rect(el, "frame")?;
            self.s(o, "NSFrame", &s);
        }
        let max = match el.find("size[@key='maxSize']") {
            Some(m) => format!("{{{}, {}}}", gs(m.get("width"))?, gs(m.get("height"))?),
            None => "{0, 0}".into(),
        };
        let Some(r) = r else { fail!("<textView> without a frame") };
        // NSTextContainer + NSLayoutManager + NSTextStorage
        let tc = self.o("NSTextContainer");
        let lm = self.o("NSLayoutManager");
        self.r(tc, "NSLayoutManager", lm);
        self.nil(tc, "NSTextLayoutManager");
        self.r(tc, "NSTextView", o);
        let w = num(r.get("width"))?;
        self.f(tc, "NSWidth", w);
        self.f(tc, "NSMinWidth", 15.0);
        self.i8(tc, "NSTCFlags", 1);
        let ts = self.o("NSTextStorage");
        let ms = self.o("NSMutableString");
        self.v(ms, "NS.bytes", Val::Data(vec![]));
        self.r(ts, "NSString", ms);
        self.nil(ts, "NSDelegate");
        self.r(lm, "NSTextStorage", ts);
        let tcs = self.arr("NSMutableArray");
        self.push(tcs, tc);
        self.r(lm, "NSTextContainers", tcs);
        self.i8(lm, "NSLMFlags", 102);
        self.nil(lm, "NSDelegate");
        let sd = self.shared_data(el)?;
        self.nr(o, "NSSuperview", sup);
        self.layer_and_translate_plain(el, o);
        self.ib_tail(o);
        self.r(o, "NSTextContainer", tc);
        self.r(o, "NSSharedData", sd);
        self.v(o, "NSTVFlags", Val::I16(if vert { 134 } else { 132 }));
        if vert {
            self.s(o, "NSMaxSize", &max);
        }
        self.nil(o, "NSDelegate");
        if let Some(c) = el.find("color[@key='textColor']") {
            let c = self.color(Some(c))?;
            self.r(o, "NSTextViewTextColor", c);
        }
        Ok(o)
    }

    fn layer_and_translate_plain(&mut self, el: &El, o: Id) {
        if el.get("wantsLayer") == Some("YES") {
            self.t(o, "NSViewIsLayerTreeHost", false);
        }
        self.t(o, "NSViewWantsBestResolutionOpenGLSurface", false);
    }

    /// NSTextViewSharedData: NSFlags bits 0x1|0x800 base, 0x2 editable, 0x4 rich text, 0x100 a drawn background,
    /// 0x200 smart insert/delete, 0x4000000 spelling correction, 0x40000000 incremental search
    fn shared_data(&mut self, el: &El) -> R<Id> {
        let sd = self.o("NSTextViewSharedData");
        let bg = el.find("color[@key='backgroundColor']");
        let yes = |k: &str| el.get(k) == Some("YES");
        let mut flags = 0x801;
        for (on, bit) in [
            (el.get("richText") != Some("NO"), 0x4),
            (el.get("editable") != Some("NO"), 0x2),
            (bg.is_some() && el.get("drawsBackground") != Some("NO"), 0x100),
            (yes("smartInsertDelete"), 0x200),
            (yes("spellingCorrection"), 0x400_0000),
            (yes("incrementalSearchingEnabled"), 0x4000_0000),
        ] {
            if on {
                flags |= bit;
            }
        }
        self.t(sd, "NSAutomaticTextCompletionDisabled", el.get("textCompletion") != Some("NO"));
        self.v(sd, "NSFlags", fit(flags));
        self.i8(sd, "NSMoreFlags", if el.has("allowsCharacterPickerTouchBarItem") { 3 } else { 1 });
        self.v(sd, "NSTextCheckingTypes", fit(0));
        self.nil(sd, "NSMarkedAttributes");
        let c = self.color(bg)?;
        self.r(sd, "NSBackgroundColor", c);
        let sel = self.arr("NSDictionary");
        for (k, name) in [("NSBackgroundColor", "selectedTextBackgroundColor"), ("NSColor", "selectedTextColor")] {
            self.push_s(sel, k);
            let c = self.catalog_color(Some("System"), Some(name))?;
            self.push(sel, c);
        }
        self.r(sd, "NSSelectedAttributes", sel);
        let ins = match el.find("color[@key='insertionPointColor']") {
            Some(c) => self.color(Some(c))?,
            None => self.catalog_color(Some("System"), Some("textInsertionPointColor"))?,
        };
        self.r(sd, "NSInsertionColor", ins);
        let link = self.arr("NSDictionary");
        self.push_s(link, "NSColor");
        let c = self.catalog_color(Some("System"), Some("linkColor"))?;
        self.push(link, c);
        self.push_s(link, "NSCursor");
        let c = self.cursor("{8, -8}", 13);
        self.push(link, c);
        self.push_s(link, "NSUnderline");
        let n = self.number(Val::I8(1));
        self.push(link, n);
        self.r(sd, "NSLinkAttributes", link);
        self.nil(sd, "NSDefaultParagraphStyle");
        self.nil(sd, "NSTextFinder");
        self.i8(sd, "NSPreferredTextFinderStyle", 0);
        self.nil(sd, "NSTextHighlightAttributes");
        self.v(sd, "NSWritingToolsFlags", fit(256));
        Ok(sd)
    }
}
