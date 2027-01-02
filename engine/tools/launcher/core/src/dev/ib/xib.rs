//! The UIKit objects of xibs (and the views storyboard scenes share with them): colors, fonts, views, labels, table
//! cells, text fields, buttons, stacks, image views, switches, sliders, constraints and runtime attributes, each in the
//! value order and creation order of Apple's goldens. Anything outside what the goldens pin is refused.
use super::nib::Val;
use super::{crash, pf, pi, refuse, sort_by_opt, swift_class, Ctx, Ev, Fail, Kv, B, P, R};
use crate::dev::py::{f32_of, fmt_g, repr_dict, repr_f64, repr_list, repr_opt, repr_str};
use crate::dev::xmltree::El;
use std::collections::HashMap;

/// A color's components: ('white', w, a) or ('rgba', r, g, b, a)
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Spec {
    White(f64, f64),
    Rgba(f64, f64, f64, f64),
}

/// The document's <resources>: systemColor and namedColor tables
#[derive(Default)]
pub struct Res {
    pub system: Vec<(String, Spec)>,
    pub named: Vec<(String, Spec)>,
}

fn lookup<'s>(t: &'s [(String, Spec)], name: &str) -> Option<&'s Spec> {
    t.iter().rev().find(|(n, _)| n == name).map(|(_, s)| s)
}

const SYSTEM_COLORS: [(&str, Spec); 7] = [
    // synthesized table / clear colors (selectionStyle="none" cells)
    ("tableCellPlainBackgroundColor", Spec::White(1.0, 1.0)),
    ("clearColor", Spec::White(0.0, 0.0)),
    // calibratedWhite white 1 (dotnet new ios LaunchScreen) and opaque gamma 2.2 white (golden RDVTabBar LaunchScreen)
    ("whiteColor", Spec::White(1.0, 1.0)),
    ("systemBackgroundColor", Spec::White(1.0, 1.0)),
    ("labelColor", Spec::White(0.0, 1.0)),
    // not in document resources (gold Inspector tableView background)
    ("systemGroupedBackgroundColor", Spec::Rgba(0.9490196078, 0.9490196078, 0.9686274510, 1.0)),
    ("", Spec::White(0.0, 0.0)),
];

/// UICTFontTextStyle -> (font name, UIFontTraits, NSSize) at deployment target 17
const FONT_STYLES: [(&str, &str, i64, f64); 5] = [
    ("UICTFontTextStyleBody", ".SFUI-Regular", 0, 14.0),
    ("UICTFontTextStyleFootnote", ".SFUI-Regular", 0, 12.0),
    ("UICTFontTextStyleSubhead", ".SFUI-Regular", 0, 12.0),
    ("UICTFontTextStyleHeadline", ".SFUI-Semibold", 2, 14.0),
    ("UICTFontTextStyleTitle1", ".SFUI-Regular", 0, 25.0),
];

pub const EVENT_MASKS: [(&str, i64); 16] = [
    ("touchDown", 1),
    ("touchDownRepeat", 2),
    ("touchDragInside", 4),
    ("touchDragOutside", 8),
    ("touchDragEnter", 16),
    ("touchDragExit", 32),
    ("touchUpInside", 64),
    ("touchUpOutside", 128),
    ("touchCancel", 256),
    ("valueChanged", 4096),
    ("primaryActionTriggered", 8192),
    ("menuActionTriggered", 16384),
    ("editingDidBegin", 65536),
    ("editingChanged", 131072),
    ("editingDidEnd", 262144),
    ("editingDidEndOnExit", 524288),
];
const LINE_BREAK_MODES: [(&str, i64); 6] = [("wordWrap", 0), ("characterWrap", 1), ("clip", 2), ("headTruncation", 3), ("tailTruncation", 4), ("middleTruncation", 5)];
pub const RESIZE_FLAGS: [(&str, i64); 6] = [("widthSizable", 2), ("heightSizable", 16), ("flexibleMinX", 1), ("flexibleMaxX", 4), ("flexibleMinY", 8), ("flexibleMaxY", 32)];
const BUTTON_STATES: [(&str, i64); 4] = [("normal", 0), ("highlighted", 1), ("disabled", 2), ("selected", 4)];
pub const CONTENT_MODES: [(&str, i64); 8] = [("scaleToFill", 0), ("center", 4), ("left", 7), ("scaleAspectFit", 1), ("redraw", 3), ("top", 5), ("bottom", 6), ("right", 8)];
/// NSLayoutAttribute as Apple encodes it (standard order shifted by one)
pub const ATTRIBUTES: &str = "left=1,right=2,top=3,bottom=4,leading=5,trailing=6,width=7,height=8,centerX=9,centerY=10,baseline=11,firstBaseline=12,lastBaseline=11";
const MARGIN_V2: [(&str, i64); 4] = [("topMargin", 15), ("bottomMargin", 16), ("leadingMargin", 17), ("trailingMargin", 18)];
const MARGIN_BASE: [(&str, &str); 4] = [("topMargin", "top"), ("bottomMargin", "bottom"), ("leadingMargin", "leading"), ("trailingMargin", "trailing")];
const TEXT_ALIGNMENTS: [(&str, i64); 4] = [("natural", 4), ("left", 0), ("center", 1), ("right", 2)];
const SYMBOL_SCALES: [(&str, i64); 2] = [("small", 1), ("medium", 2)];

/// A table written as "name=value,..." (numbers)
pub fn pairs(t: &'static str) -> impl Iterator<Item = (&'static str, i64)> {
    t.split(',').filter_map(|p| p.split_once('=')).map(|(k, v)| (k, v.parse().unwrap_or(0)))
}

pub fn num(t: &'static str, k: &str) -> Option<i64> {
    pairs(t).find(|(n, _)| *n == k).map(|(_, v)| v)
}

pub fn get<T: Copy>(t: &[(&str, T)], k: &str) -> Option<T> {
    t.iter().find(|(n, _)| *n == k).map(|(_, v)| *v)
}

pub fn attr_num(a: &str) -> i64 {
    num(ATTRIBUTES, a).or(get(&MARGIN_V2, a)).unwrap_or(0)
}

pub fn margin_base(a: &str) -> &str {
    get(&MARGIN_BASE, a).unwrap_or(a)
}

pub fn attr<'e>(el: &'e El, name: &str, where_: &str) -> R<&'e str> {
    el.get(name).map_or_else(|| Err(Fail::Refuse(format!("<{}> is missing attribute {} ({where_})", el.tag, repr_str(name)))), Ok)
}

pub fn sub<'e>(el: &'e El, key: &str, where_: &str) -> R<&'e El> {
    el.find(&format!("*[@key='{key}']")).map_or_else(|| Err(Fail::Refuse(format!("<{}> is missing <key='{key}'> subelement ({where_})", el.tag))), Ok)
}

/// Apple gives a view or image view saved without a design-time frame a 1000 x 1000 one at the origin
pub const FRAMELESS_TAGS: [&str; 2] = ["view", "imageView"];
pub const FRAMELESS_RECT: [f64; 4] = [0.0, 0.0, 1000.0, 1000.0];

pub fn frame(el: &El) -> R<[f64; 4]> {
    if FRAMELESS_TAGS.contains(&el.tag.as_str()) && el.find("rect[@key='frame']").is_none() {
        return Ok(FRAMELESS_RECT);
    }
    let rect = sub(el, "frame", &el.tag)?;
    let f = |k: &str, d: Option<&str>| rect.get(k).or(d).and_then(crate::dev::py::float);
    match (f("x", Some("0.0")), f("y", Some("0.0")), f("width", None), f("height", None)) {
        (Some(x), Some(y), Some(w), Some(h)) => Ok([x, y, w, h]),
        _ => refuse!("<{}> has an unparsable frame rect", el.tag),
    }
}

/// (bounds, center) of an element's frame
pub fn bounds_center(el: &El) -> R<([f64; 4], [f64; 2])> {
    let [x, y, w, h] = frame(el)?;
    Ok(([0.0, 0.0, w, h], [x + w / 2.0, y + h / 2.0]))
}

/// Maps the element's id (when it has one) to its object
pub fn set_id(id_map: &mut Ids, el: &El, o: usize) {
    if let Some(i) = el.get("id").filter(|i| !i.is_empty()) {
        id_map.insert(i.into(), o);
    }
}

pub fn add_frame(b: &mut B, o: usize, el: &El) -> R<()> {
    let (bounds, c) = bounds_center(el)?;
    b.add_geom(o, "UIBounds", &bounds);
    b.add_geom(o, "UICenter", &c);
    Ok(())
}

pub fn autoresizing_mask(el: &El, where_: &str, default: i64) -> R<i64> {
    let Some(m) = el.find("autoresizingMask[@key='autoresizingMask']") else { return Ok(default) };
    let mask = RESIZE_FLAGS.iter().filter(|(f, _)| m.get(f) == Some("YES")).fold(0, |a, (_, bit)| a | bit);
    let mut allowed = vec!["key"];
    allowed.extend(RESIZE_FLAGS.iter().map(|(f, _)| *f));
    let unknown = m.unknown_attrs(&allowed);
    if !unknown.is_empty() {
        refuse!("<{}> autoresizingMask has unsupported {} ({where_})", el.tag, repr_list(&unknown));
    }
    Ok(mask)
}

/// A user-visible string: NSLocalizableString in localized storyboards (keyed for .strings extraction), else (and for
/// the empty string) the pooled plain string
pub fn localizable(b: &mut B, text: &str, key: Option<String>) -> usize {
    match key {
        Some(key) if !text.is_empty() && b.ctx.localize => {
            let o = b.new_obj("NSLocalizableString");
            b.add(o, "NS.bytes", Val::Data(text.as_bytes().to_vec()));
            b.add_str(o, "NSKey", &key);
            b.add_str(o, "NSDev", text);
            o
        }
        _ => b.string(text),
    }
}

fn id_key(el: &El, suffix: &str) -> Option<String> {
    el.get("id").filter(|i| !i.is_empty()).map(|i| format!("{i}.{suffix}"))
}

// ---------------------------------------------------------------- colors

pub fn build_color(b: &mut B, name: &str, where_: &str, res: Option<&Res>) -> R<usize> {
    let res = res.filter(|r| !r.system.is_empty());
    let key = format!("{name}|{:?}", res.and_then(|r| lookup(&r.system, name)));
    if let Some(&o) = b.colors.get(&key) {
        return Ok(o);
    }
    let o = color_new(b, name, where_, res)?;
    b.colors.insert(key, o);
    Ok(o)
}

/// The component keys of a spec: a -Double only when the float32 loses precision, NSRGB from %.3g with three components
/// when opaque
fn components(b: &mut B, c: usize, spec: Spec) -> usize {
    match spec {
        Spec::White(w, al) => {
            b.add_i8(c, "UIColorComponentCount", 2);
            b.add_f32(c, "UIWhite", w);
            b.add_f32(c, "UIAlpha", al);
            let t = if al == 1.0 { fmt_g(w, 6) } else { format!("{} {}", fmt_g(w, 6), fmt_g(al, 6)) };
            b.add(c, "NSWhite", Val::Data(t.into_bytes()));
            b.add_i8(c, "NSColorSpace", 4);
        }
        Spec::Rgba(r, g, bl, al) => {
            b.add_i8(c, "UIColorComponentCount", 4);
            for (k, v) in [("UIRed", r), ("UIGreen", g), ("UIBlue", bl), ("UIAlpha", al)] {
                b.add_f32(c, k, v);
                if f32_of(v) != v {
                    b.add_f64(c, &format!("{k}-Double"), v);
                }
            }
            let comps: &[f64] = if al == 1.0 { &[r, g, bl] } else { &[r, g, bl, al] };
            b.add(c, "NSRGB", Val::Data(comps.iter().map(|v| fmt_g(*v, 3)).collect::<Vec<_>>().join(" ").into_bytes()));
            b.add_i8(c, "NSColorSpace", 2);
        }
    }
    c
}

fn color_new(b: &mut B, name: &str, where_: &str, res: Option<&Res>) -> R<usize> {
    let sys = SYSTEM_COLORS[..6].iter().find(|(n, _)| *n == name).map(|(_, s)| *s);
    let Some(mut spec) = sys.or_else(|| res.and_then(|r| lookup(&r.system, name).copied())) else { refuse!("unsupported color {} ({where_})", repr_str(name)) };
    if let Spec::Rgba(r, g, bl, a) = spec {
        // Apple rounds system color component doubles to 10 significant digits
        let t = |v: f64| fmt_g(v, 10).parse::<f64>().unwrap();
        spec = Spec::Rgba(t(r), t(g), t(bl), t(a));
    }
    let c = b.new_obj("UIColor");
    b.add_str(c, "UISystemColorName", name);
    Ok(components(b, c, spec))
}

/// An uncached UIColor clearColor
pub fn clear_color(b: &mut B, where_: &str) -> R<usize> {
    color_new(b, "clearColor", where_, None)
}

/// A <color name=.../> from a <namedColor> resource: a dynamic catalog color with the raw XML doubles
pub fn named_color(b: &mut B, name: &str, res: Option<&Res>, where_: &str) -> R<usize> {
    let Some(res) = res else { return crash("'NoneType' object has no attribute 'get'") };
    let spec = lookup(&res.named, name).copied();
    let key = format!("named:{name}|{spec:?}");
    if let Some(&o) = b.colors.get(&key) {
        return Ok(o);
    }
    let Some(spec) = spec else { refuse!("unsupported color {}: no namedColor resource ({where_})", repr_str(name)) };
    let c = b.new_obj("UIColor");
    b.add_str(c, "UIDynamicCatalogName", name);
    b.add_bool(c, "UIDynamicCatalogUseNibBundle", false);
    b.colors.insert(key, c);
    Ok(components(b, c, spec))
}

/// One inline <color key=.../> in any supported form
pub fn color_el(b: &mut B, el: Option<&El>, where_: &str, res: Option<&Res>) -> R<usize> {
    let Some(el) = el else { refuse!("missing <color> ({where_})") };
    let g = |k| el.get(k);
    if let Some(s) = g("systemColor") {
        return build_color(b, s, where_, res);
    }
    if let Some(n) = g("name") {
        return named_color(b, n, res, where_);
    }
    if g("white") == Some("0.0") && g("alpha") == Some("0.0") && g("customColorSpace") == Some("genericGamma22GrayColorSpace") {
        return build_color(b, "clearColor", where_, None);
    }
    // opaque white in the gamma 2.2 gray space is UIColor.whiteColor (golden RDVTabBar LaunchScreen)
    if g("white") == Some("1") && g("alpha") == Some("1") && g("customColorSpace") == Some("genericGamma22GrayColorSpace") {
        return build_color(b, "whiteColor", where_, None);
    }
    if g("red").is_some() {
        return rgb_color(b, el, where_);
    }
    if g("white").is_some() && g("customColorSpace") == Some("calibratedWhite") {
        return calibrated_white(b, el, where_);
    }
    // the older spelling (dotnet new ios): Apple's ibtool 27.2 compiles white 1 / alpha 1 to the cached whiteColor
    if g("colorSpace") == Some("calibratedWhite") && g("customColorSpace").is_none() && g("white") == Some("1") && g("alpha") == Some("1") {
        return build_color(b, "whiteColor", where_, None);
    }
    // General grayscale inline colors (`genericGamma22GrayColorSpace`, `genericWhite`, `deviceWhite`,
    // and legacy `colorSpace="calibratedWhite"|"deviceWhite"` with arbitrary white/alpha values).
    if g("white").is_some() {
        let custom_gray_ok = g("colorSpace") == Some("custom")
            && matches!(
                g("customColorSpace"),
                Some("genericGamma22GrayColorSpace" | "genericWhite" | "deviceWhite" | "sRGB" | "displayP3")
            );
        let legacy_gray_ok =
            matches!(g("colorSpace"), Some("calibratedWhite" | "deviceWhite")) && g("customColorSpace").is_none();
        if custom_gray_ok || legacy_gray_ok {
            return gray_color(b, el, where_);
        }
    }
    refuse!("unsupported color element {} ({where_})", repr_dict(&el.attrs))
}

/// An inline grayscale color (`genericGamma22GrayColorSpace` / `deviceWhite` / legacy white spaces):
/// encodes native UIKit `Spec::White(white, alpha)` (`UIColorComponentCount = 2`, `NSColorSpace = 4`).
fn gray_color(b: &mut B, el: &El, where_: &str) -> R<usize> {
    let w = pf(Some(attr(el, "white", where_)?))?;
    let al = match el.get("alpha") {
        Some(v) => pf(Some(v))?,
        None => 1.0,
    };
    let c = b.new_obj("UIColor");
    Ok(components(b, c, Spec::White(w, al)))
}

/// <color white= alpha= customColorSpace="calibratedWhite"> (Xcode 7-era documents): an RGB color with the white
/// repeated; the white goes through float32 and both are rounded to ten significant digits
fn calibrated_white(b: &mut B, el: &El, where_: &str) -> R<usize> {
    if el.get("colorSpace") != Some("custom") {
        refuse!("<color> {} is not a custom-space color ({where_})", repr_dict(&el.attrs));
    }
    let w = fmt_g(f32_of(pf(Some(attr(el, "white", where_)?))?), 10).parse::<f64>().unwrap();
    let al = fmt_g(pf(Some(attr(el, "alpha", where_)?))?, 10).parse::<f64>().unwrap();
    let c = b.new_obj("UIColor");
    Ok(components(b, c, Spec::Rgba(w, w, w, al)))
}

/// An inline RGB color (sRGB, Display P3, calibrated/generic/device RGB): float32 components, each followed by its
/// document double when the float32 loses precision
fn rgb_color(b: &mut B, el: &El, where_: &str) -> R<usize> {
    let custom_ok = el.get("colorSpace") == Some("custom")
        && matches!(el.get("customColorSpace"), Some("sRGB" | "displayP3" | "calibratedRGB" | "genericRGB"));
    let legacy_ok = matches!(el.get("colorSpace"), Some("calibratedRGB" | "deviceRGB")) && el.get("customColorSpace").is_none();
    if !custom_ok && !legacy_ok {
        refuse!("<color> {} is not an sRGB color ({where_})", repr_dict(&el.attrs));
    }
    let mut comps = [0.0; 4];
    for (v, k) in comps.iter_mut().zip(["red", "green", "blue", "alpha"]) {
        *v = pf(Some(attr(el, k, where_)?))?;
    }
    let [r, g, bl, al] = comps;
    let c = b.new_obj("UIColor");
    Ok(components(b, c, Spec::Rgba(r, g, bl, al)))
}

// ---------------------------------------------------------------- fonts

pub fn build_font(b: &mut B, fd: &El, where_: &str) -> R<usize> {
    let key = match fd.get("style") {
        Some(s) => format!("style|{s}"),
        None => format!("{:?}|{:?}", fd.get("type"), fd.get("pointSize")),
    };
    if let Some(&o) = b.fonts.get(&key) {
        return Ok(o);
    }
    let o = font_new(b, fd, where_)?;
    b.fonts.insert(key, o);
    Ok(o)
}

fn font_tail(b: &mut B, f: usize, name: &str, size: f64, traits: i64) {
    b.add_nil(f, "UIFontTextStyleForScaling");
    b.add_f64(f, "UIFontPointSizeForScaling", 0.0);
    b.add_f64(f, "UIFontMaximumPointSizeAfterScaling", 0.0);
    b.add_i8(f, "UIFontTraits", traits);
    b.add_bool(f, "UISystemFont", false);
    b.add_str(f, "NSName", name);
    b.add_f64(f, "NSSize", size);
}

fn font_new(b: &mut B, fd: &El, where_: &str) -> R<usize> {
    if let Some(style) = fd.get("style") {
        let Some(&(_, name, traits, size)) = FONT_STYLES.iter().find(|s| s.0 == style) else { refuse!("unsupported fontDescription style {} ({where_})", repr_str(style)) };
        let f = b.new_obj("UIFont");
        b.add_str(f, "UIFontName", name);
        b.add_str(f, "UIIBTextStyle", style);
        b.add_f64(f, "UIFontPointSize", 0.0);
        font_tail(b, f, name, size, traits);
        return Ok(f);
    }
    let (Some(ty @ ("system" | "boldSystem")), Some(ps)) = (fd.get("type"), fd.get("pointSize")) else { refuse!("unsupported fontDescription {} ({where_})", repr_dict(&fd.attrs)) };
    let size = pf(Some(ps))?;
    // boldSystem (React Native's template): .SFUI-Bold, the emphasized usage overridden by the bold usage, in a mutable
    // dictionary, with the bold trait
    let bold = ty == "boldSystem";
    let name = if bold { ".SFUI-Bold" } else { ".SFUI-Regular" };
    let f = b.new_obj("UIFont");
    b.add_str(f, "UIFontName", name);
    let desc = b.new_obj("UIFontDescriptor");
    let entries: &[(&str, Option<&str>)] = if bold {
        &[("NSCTFontUIUsageAttribute", Some("CTFontEmphasizedUsage")), ("NSCTFontUIUsageOverrideAttribute", Some("CTFontBoldUsage")), ("NSFontSizeAttribute", None)]
    } else {
        &[("NSCTFontUIUsageAttribute", Some("CTFontRegularUsage")), ("NSFontSizeAttribute", None)]
    };
    let attrs = b.new_obj(if bold { "NSMutableDictionary" } else { "NSDictionary" });
    b.add_bool(attrs, "NSInlinedValue", false);
    for (k, v) in entries {
        b.add_str(attrs, "UINibEncoderEmptyKey", k);
        let item = match v {
            Some(v) => b.string(v),
            None => {
                let n = b.new_obj("NSNumber");
                b.add_f64(n, "NS.dblval", size);
                n
            }
        };
        b.push(attrs, item);
    }
    b.add_ref(desc, "UIFontDescriptorAttributes", attrs);
    b.add(desc, "UIFontDescriptorOptions", Val::I64(2147517444));
    b.add_ref(f, "UIFontDescriptor", desc);
    b.add_f64(f, "UIFontPointSize", size);
    font_tail(b, f, name, size, if bold { 2 } else { 0 });
    Ok(f)
}

// ---------------------------------------------------------------- element shapes

fn allowed_attrs(shape: &str) -> Option<Vec<&'static str>> {
    let a = match shape {
        "view" => "key contentMode id opaque clipsSubviews multipleTouchEnabled autoresizesSubviews translatesAutoresizingMaskIntoConstraints customClass customModule customModuleProvider preservesSuperviewLayoutMargins insetsLayoutMarginsFromSafeArea tag userLabel hidden userInteractionEnabled placeholderIntrinsicWidth placeholderIntrinsicHeight horizontalHuggingPriority verticalHuggingPriority horizontalCompressionResistancePriority verticalCompressionResistancePriority ambiguous misplaced semanticContentAttribute",
        "scrollView" => "key contentMode id opaque clipsSubviews multipleTouchEnabled autoresizesSubviews translatesAutoresizingMaskIntoConstraints customClass customModule customModuleProvider preservesSuperviewLayoutMargins insetsLayoutMarginsFromSafeArea tag userLabel hidden userInteractionEnabled placeholderIntrinsicWidth placeholderIntrinsicHeight horizontalHuggingPriority verticalHuggingPriority horizontalCompressionResistancePriority verticalCompressionResistancePriority ambiguous misplaced semanticContentAttribute scrollEnabled showsHorizontalScrollIndicator showsVerticalScrollIndicator bounces alwaysBounceVertical alwaysBounceHorizontal pagingEnabled directionalLockEnabled delaysContentTouches canCancelContentTouches bouncesZoom keyboardDismissMode contentInsetAdjustmentBehavior indicatorStyle minimumZoomScale maximumZoomScale decelerationRate",
        "label" => "contentMode id opaque userInteractionEnabled text textAlignment horizontalHuggingPriority verticalHuggingPriority translatesAutoresizingMaskIntoConstraints lineBreakMode baselineAdjustment adjustsFontSizeToFit adjustsFontForContentSizeCategory numberOfLines minimumScaleFactor adjustsLetterSpacingToFitWidth preferredMaxLayoutWidth horizontalCompressionResistancePriority verticalCompressionResistancePriority ambiguous customClass customModule customModuleProvider userLabel clipsSubviews minimumFontSize",
        "placeholder" => "placeholderIdentifier id userLabel customClass customModule customModuleProvider",
        "tableViewCell" => "clipsSubviews contentMode preservesSuperviewLayoutMargins selectionStyle accessoryType indentationWidth reuseIdentifier textLabel detailTextLabel style id customClass customModule customModuleProvider",
        "tableViewCellContentView" => "key opaque clipsSubviews multipleTouchEnabled contentMode preservesSuperviewLayoutMargins insetsLayoutMarginsFromSafeArea tableViewCell id",
        "cell-label" => "opaque multipleTouchEnabled contentMode insetsLayoutMarginsFromSafeArea text textAlignment lineBreakMode baselineAdjustment adjustsFontForContentSizeCategory adjustsFontSizeToFit ambiguous id",
        "stackView" => "opaque contentMode id axis distribution alignment spacing translatesAutoresizingMaskIntoConstraints",
        "textField" => "opaque contentMode id clipsSubviews hidden userLabel contentHorizontalAlignment contentVerticalAlignment placeholder text textAlignment borderStyle clearButtonMode adjustsFontForContentSizeCategory minimumFontSize translatesAutoresizingMaskIntoConstraints horizontalHuggingPriority verticalHuggingPriority horizontalCompressionResistancePriority verticalCompressionResistancePriority customClass customModule customModuleProvider",
        "button" => "opaque contentMode id contentHorizontalAlignment contentVerticalAlignment buttonType lineBreakMode translatesAutoresizingMaskIntoConstraints customClass customModule customModuleProvider enabled selected highlighted userLabel hidden horizontalHuggingPriority verticalHuggingPriority horizontalCompressionResistancePriority verticalCompressionResistancePriority",
        "imageView" => "contentMode id opaque clipsSubviews userInteractionEnabled image catalog horizontalHuggingPriority verticalHuggingPriority translatesAutoresizingMaskIntoConstraints",
        "switch" => "opaque contentMode id userLabel ambiguous horizontalHuggingPriority verticalHuggingPriority contentHorizontalAlignment contentVerticalAlignment translatesAutoresizingMaskIntoConstraints on customClass customModule customModuleProvider",
        "slider" => "opaque contentMode id userLabel contentHorizontalAlignment contentVerticalAlignment value minValue maxValue translatesAutoresizingMaskIntoConstraints customClass customModule customModuleProvider",
        "collectionView" => "key clipsSubviews multipleTouchEnabled contentMode dataMode prefetchingEnabled translatesAutoresizingMaskIntoConstraints id",
        "collectionViewFlowLayout" => "key automaticEstimatedItemSize minimumLineSpacing minimumInteritemSpacing sectionInsetReference id",
        "collectionViewCell" => "opaque clipsSubviews multipleTouchEnabled contentMode reuseIdentifier id userLabel customClass customModule customModuleProvider",
        "collectionReusableView" => "key opaque clipsSubviews multipleTouchEnabled contentMode reuseIdentifier id customClass customModule customModuleProvider",
        "collectionViewCellContentView" => "key opaque clipsSubviews multipleTouchEnabled contentMode insetsLayoutMarginsFromSafeArea id",
        _ => return None,
    };
    Some(a.split_whitespace().collect())
}

fn allowed_subs(shape: &str) -> &'static [&'static str] {
    match shape {
        "view" => &["frame", "autoresizingMask", "backgroundColor", "tintColor", "canvasLocation", "viewLayoutGuide", "subviews", "constraints", "userDefinedRuntimeAttributes", "connections"],
        "scrollView" => &["frame", "autoresizingMask", "backgroundColor", "tintColor", "canvasLocation", "viewLayoutGuide", "subviews", "constraints", "userDefinedRuntimeAttributes", "connections", "inset"],
        "switch" => &["frame", "autoresizingMask", "onTintColor", "connections"],
        "slider" => &["frame", "autoresizingMask", "thumbTintColor", "connections", "constraints"],
        "label" => &["frame", "fontDescription", "highlightedColor", "textColor", "canvasLocation", "userDefinedRuntimeAttributes", "constraints", "connections"],
        "imageView" => &["frame", "constraints", "autoresizingMask", "tintColor", "userDefinedRuntimeAttributes", "connections"],
        "placeholder" => &[],
        "tableViewCell" => &["frame", "autoresizingMask", "contentView", "connections", "canvasLocation", "userDefinedRuntimeAttributes"],
        "tableViewCellContentView" => &["frame", "autoresizingMask", "subviews", "constraints"],
        "collectionView" => &["frame", "autoresizingMask", "backgroundColor", "tintColor", "cells", "sectionHeaderView", "collectionViewLayout", "connections", "viewLayoutGuide"],
        "collectionViewFlowLayout" => &["itemSize", "headerReferenceSize", "footerReferenceSize", "sectionInset"],
        "collectionViewCell" => &["frame", "autoresizingMask", "contentView", "backgroundColor", "connections", "customSize"],
        "collectionReusableView" => &["frame", "autoresizingMask", "subviews", "constraints", "connections", "viewLayoutGuide"],
        "collectionViewCellContentView" => &["frame", "autoresizingMask", "subviews", "constraints", "viewLayoutGuide"],
        "tableView" => &["frame", "autoresizingMask", "color", "sections", "prototypes", "connections", "rect"],
        "cell-label" => &["frame", "autoresizingMask", "fontDescription", "textColor", "highlightedColor"],
        "stackView" => &["frame", "subviews", "autoresizingMask", "constraints", "userDefinedRuntimeAttributes", "connections"],
        "textField" => &["frame", "autoresizingMask", "fontDescription", "textInputTraits", "constraints", "userDefinedRuntimeAttributes", "connections"],
        "button" => &["frame", "autoresizingMask", "constraints", "fontDescription", "imageEdgeInsets", "contentEdgeInsets", "titleEdgeInsets", "tintColor", "normal", "highlighted", "disabled", "selected", "userDefinedRuntimeAttributes", "connections"],
        _ => &[],
    }
}

pub fn check_shape(el: &El, where_: &str, shape: Option<&str>) -> R<()> {
    let shape = shape.unwrap_or(&el.tag);
    let Some(allowed) = allowed_attrs(shape) else { refuse!("unsupported element <{}> ({where_})", el.tag) };
    let unknown = el.unknown_attrs(&allowed);
    if !unknown.is_empty() {
        if super::lenient_shape() {
            eprintln!("warning: ibtool: ignoring unsupported <{}> attribute(s) {} ({where_})", el.tag, repr_list(&unknown));
        } else {
            refuse!("<{}> has unsupported attribute(s) {} ({where_})", el.tag, repr_list(&unknown));
        }
    }
    let mut extra: Vec<&str> = el
        .kids
        .iter()
        .map(|c| if c.tag == "viewLayoutGuide" { c.tag.as_str() } else { c.get("key").filter(|k| !k.is_empty()).unwrap_or(&c.tag) })
        .filter(|s| {
            !allowed_subs(shape).contains(s)
                && *s != "userGuides"
                && !(shape == "view" && s.starts_with("simulated") && s.ends_with("Metrics"))
        })
        .collect();
    extra.sort();
    extra.dedup();
    if !extra.is_empty() {
        if super::lenient_shape() {
            eprintln!("warning: ibtool: ignoring unsupported <{}> subelement(s) {} ({where_})", el.tag, repr_list(&extra));
        } else {
            refuse!("<{}> has unsupported subelement(s) {} ({where_})", el.tag, repr_list(&extra));
        }
    }
    Ok(())
}

/// The ids the element's own constraints name
pub fn constraint_items(el: &El) -> Vec<&str> {
    let mut out = vec![];
    if let Some(c) = el.find("constraints") {
        for c in c.findall("constraint") {
            for end in ["firstItem", "secondItem"] {
                if let Some(v) = c.get(end).filter(|v| !v.is_empty()) {
                    out.push(v);
                }
            }
        }
    }
    out
}

pub fn view_tail(b: &mut B, o: usize) {
    b.add_i8(o, "UIViewSemanticContentAttribute", 0);
    b.add_nil(o, "UIViewLargeContentStoredProperties");
}

pub type Ids<'a> = HashMap<String, usize>;

/// A nested stack's deferred list in a place that expects objects (see build_stack_view)
pub const NESTED: usize = usize::MAX;
pub type Pairs<'a> = Vec<(&'a El, usize)>;

/// Canonical event tuple order used across xib.rs and storyboard.rs: [selector, source, destination, eventType].
#[inline]
pub fn make_event(sel: P, src: P, dst: P, ev: P) -> Ev {
    [sel, src, dst, ev]
}

/// What a subview returns: its object, constraint groups, outlets (source, prop, dest), deferred outlets
/// (source, prop, dest_id) resolved once sibling subviews are built, events ([selector, source, destination,
/// event type]), runtime-attribute pairs, deferred stack subtrees
pub struct Kid<'a> {
    pub obj: usize,
    pub groups: Vec<Vec<usize>>,
    pub outlets: Vec<(usize, String, usize)>,
    pub pending_outlets: Vec<(usize, String, String)>,
    pub events: Vec<Ev>,
    pub pairs: Pairs<'a>,
    pub deferred: Vec<Vec<usize>>,
}

/// A <view> (UIView, or UIClassSwapper for a customClass). Returns (obj, decode list, outlets, events, pairs); the
/// decode list follows Apple's xib order: the view, its direct subviews, its constraint group, each direct subview's
/// group, then deferred stack-arranged subtrees.
pub fn build_view<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: Option<&'a Res>, top: bool, id_map: &mut Ids<'a>) -> R<(usize, Vec<usize>, Vec<(usize, String, usize)>, Vec<Ev>, Pairs<'a>)> {
    check_shape(el, where_, None)?;
    let mode = attr(el, "contentMode", where_)?;
    if mode != "scaleToFill" {
        refuse!("<view> contentMode={} not supported ({where_})", repr_str(mode));
    }
    let is_scroll = el.tag == "scrollView";
    let base_cls = if is_scroll { "UIScrollView" } else { "UIView" };
    let cls = swift_class(&b.ctx, el);
    let o = b.new_obj(if cls.is_some() { "UIClassSwapper" } else { base_cls });
    add_frame(b, o, el)?;
    let cons_el = el.find("constraints");
    let subs_el = el.find("subviews");
    let mut bg_slot = None;
    let mut subs = None;
    if subs_el.is_some() {
        let s = b.array("NSMutableArray", &[]);
        b.add_ref(o, "UISubviews", s);
        bg_slot = Some(b.nvals(o));
        subs = Some(s);
    }
    b.add_bool(o, "UIDeepDrawRect", false);
    if el.get("opaque") != Some("NO") {
        b.add_bool(o, "UIOpaque", false);
    }
    if let Some(h) = el.get("hidden") {
        b.add_bool(o, "UIHidden", h != "YES");
    }
    if let Some(ui) = el.get("userInteractionEnabled") {
        b.add_bool(o, "UIUserInteractionDisabled", ui != "NO");
    }
    if let Some(cs) = el.get("clipsSubviews") {
        b.add_bool(o, "UIClipsToBounds", cs != "YES");
    }
    if let Some(tag) = el.get("tag") {
        let v = pi(Some(tag))?;
        if v != 0 {
            b.add_int_fit(o, "UITag", v);
        }
    }
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, if top { 18 } else { 36 })?);
    if let Some(t) = el.find("color[@key='tintColor']") {
        let c = color_el(b, Some(t), where_, res)?;
        b.add_ref(o, "UITintColor", c);
    }
    set_id(id_map, el, o);
    if is_scroll {
        for g in el.findall("viewLayoutGuide") {
            if let Some(gid) = g.get("id").filter(|id| !id.is_empty()) {
                id_map.insert(gid.to_string(), o);
            }
        }
    }
    // a subview stores UIViewDoesNotTranslateAutoresizingMaskIntoConstraints only when it is in the constraint system
    let referenced = constraint_items(el);
    let (mut kids, mut groups, mut outlets, mut pending_outlets, mut events, mut pairs, mut deferred) = (vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
    for child in subs_el.map(|s| &s.kids[..]).unwrap_or(&[]) {
        let k = build_subview(b, child, where_, res, id_map, &referenced)?;
        kids.push(k.obj);
        groups.extend(k.groups);
        outlets.extend(k.outlets);
        pending_outlets.extend(k.pending_outlets);
        events.extend(k.events);
        pairs.extend(k.pairs);
        deferred.extend(k.deferred);
    }
    for (src, prop, dst_id) in pending_outlets {
        if let Some(&dst) = id_map.get(&dst_id) {
            outlets.push((src, prop, dst));
        }
    }
    if let Some(s) = subs {
        kids.iter().for_each(|k| b.push(s, *k));
    }
    // the background key sits right after UISubviews but its color is made after the subview subtree
    if let Some(color) = el.find("color[@key='backgroundColor']") {
        let c = if let Some(sc) = color.get("systemColor") {
            build_color(b, sc, where_, res)?
        } else if color.has("name") || color.has("white") {
            color_el(b, Some(color), where_, res)?
        } else {
            rgb_color(b, color, where_)?
        };
        b.insert(o, bg_slot.unwrap_or(2), "UIBackgroundColor", Val::Ref(c));
    }
    let mut guides: (Guides, Option<usize>) = (vec![], None);
    let has_safe_guide = if let Some(g) = el.find("viewLayoutGuide[@key='safeArea']") {
        let gid = g.get("id");
        let referenced_guide = cons_el.is_some_and(|c| c.findall("constraint").iter().any(|c| c.get("firstItem") == gid || c.get("secondItem") == gid));
        if referenced_guide {
            guides.0.push((gid.map(String::from), o));
            true
        } else {
            false
        }
    } else {
        false
    };
    let own = if cons_el.is_some() {
        let (arr, cons) = constraints_block(b, el, o, id_map, where_, has_safe_guide.then_some(&mut guides), None, None)?;
        b.add_ref(o, "UIViewAutolayoutConstraints", arr);
        cons
    } else {
        vec![]
    };
    if let Some(g) = guides.1 {
        let garr = b.array("NSMutableArray", &[g]);
        b.add_ref(o, "UIViewLayoutGuides", garr);
    }
    if el.has("preservesSuperviewLayoutMargins") {
        b.add_bool(o, "UIViewPreservesSuperviewMargins", false);
        b.add_i8(o, "UIViewPreservesSpecificSuperviewMargins", 15);
    }
    if el.has("insetsLayoutMarginsFromSafeArea") {
        b.add_i8(o, "UIViewInsetsLayoutMarginsFromSafeArea", 0);
    }
    let mut decode = vec![o];
    decode.extend(kids);
    decode.extend(own);
    groups.into_iter().chain(deferred).for_each(|g| decode.extend(g));
    view_tail(b, o);
    if is_scroll {
        b.add_i8(o, "UIScrollViewIndicatorInsetAdjustmentBehavior", 1);
        b.add_bool(o, "UIBouncesZoom", el.get("bouncesZoom") == Some("NO"));
        if el.get("scrollEnabled") == Some("NO") {
            b.add_bool(o, "UIScrollDisabled", false);
        }
        if el.get("showsHorizontalScrollIndicator") == Some("NO") {
            b.add_bool(o, "UIShowsHorizontalScrollIndicator", true);
        }
        if el.get("showsVerticalScrollIndicator") == Some("NO") {
            b.add_bool(o, "UIShowsVerticalScrollIndicator", true);
        }
        if el.get("bounces") == Some("NO") {
            b.add_bool(o, "UIBounces", true);
        }
        if el.get("alwaysBounceVertical") == Some("YES") {
            b.add_bool(o, "UIAlwaysBounceVertical", false);
        }
        if el.get("alwaysBounceHorizontal") == Some("YES") {
            b.add_bool(o, "UIAlwaysBounceHorizontal", false);
        }
        if el.get("pagingEnabled") == Some("YES") {
            b.add_bool(o, "UIPagingEnabled", false);
        }
        b.add_i8(o, "UIScrollViewContentInsetAdjustmentBehavior", 0);
    }
    if let Some(cls) = cls {
        b.add_str(o, "UIClassName", &cls);
        b.add_str(o, "UIOriginalClassName", base_cls);
    }
    if let Some(conns) = el.find("connections") {
        for oc in conns.findall("outlet") {
            let prop = oc.get("property").filter(|p| !p.is_empty());
            let dst = oc.get("destination").and_then(|d| id_map.get(d).copied());
            let (Some(prop), Some(dst)) = (prop, dst) else { refuse!("<view> unparsable outlet {} ({where_})", repr_dict(&oc.attrs)) };
            outlets.push((o, prop.to_string(), dst));
        }
        for ac in conns.findall("action") {
            events.push(make_event(P::s(ac.get("selector")), P::O(o), P::s(ac.get("destination")), P::s(ac.get("eventType"))));
        }
    }
    let mut all = uda_pairs(el, o);
    all.extend(pairs);
    Ok((o, decode, outlets, events, all))
}

/// One subview of a plain view or stack, by element kind
pub fn build_subview<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: Option<&'a Res>, id_map: &mut Ids<'a>, referenced: &[&str]) -> R<Kid<'a>> {
    let cid = el.get("id").filter(|i| !i.is_empty());
    let in_cons = cid.is_some_and(|c| referenced.contains(&c));
    let mut k = Kid { obj: 0, groups: vec![], outlets: vec![], pending_outlets: vec![], events: vec![], pairs: vec![], deferred: vec![] };
    match el.tag.as_str() {
        "label" => (k.obj, k.groups) = build_label(b, el, where_, res, id_map)?,
        "imageView" => (k.obj, k.groups) = build_image_view(b, el, where_, id_map, res, in_cons)?,
        "stackView" => k = build_stack_view(b, el, where_, res, id_map)?,
        "textField" => (k.obj, k.groups, k.outlets, k.pending_outlets, k.events) = build_text_field(b, el, where_, id_map, in_cons)?,
        "button" => (k.obj, k.groups, k.events) = build_button(b, el, where_, res, id_map, in_cons)?,
        "slider" => (k.obj, k.groups, k.events) = build_slider(b, el, where_, id_map, res)?,
        "view" | "scrollView" => {
            let (o, decode, outlets, events, pairs) = build_view(b, el, where_, res, false, id_map)?;
            // its decode list (grandkids, its constraints...) lands after this view's own group
            set_id(id_map, el, o);
            return Ok(Kid { obj: o, groups: vec![decode[1..].to_vec()], outlets, pending_outlets: vec![], events, pairs, deferred: vec![] });
        }
        t => refuse!("unsupported subview <{t}> ({where_})"),
    }
    set_id(id_map, el, k.obj);
    let mut pairs = uda_pairs(el, k.obj);
    pairs.extend(k.pairs);
    k.pairs = pairs;
    Ok(k)
}

pub fn build_label<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: Option<&'a Res>, id_map: &mut Ids<'a>) -> R<(usize, Vec<Vec<usize>>)> {
    check_shape(el, where_, None)?;
    let cls = swift_class(&b.ctx, el);
    // custom-class labels decode as UIClassSwapper
    let o = b.new_obj(if cls.is_some() { "UIClassSwapper" } else { "UILabel" });
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIUserInteractionDisabled", attr(el, "userInteractionEnabled", where_)? != "NO");
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", 36);
    let cm = attr(el, "contentMode", where_)?;
    let Some(m) = get(&CONTENT_MODES, cm) else { refuse!("<label> contentMode={} not supported ({where_})", repr_str(cm)) };
    b.add_i8(o, "UIContentMode", m);
    if let Some(cs) = el.get("clipsSubviews") {
        b.add_bool(o, "UIClipsToBounds", cs != "YES");
    }
    let Some(tr) = el.get("translatesAutoresizingMaskIntoConstraints") else { refuse!("<label> is missing translatesAutoresizingMaskIntoConstraints ({where_})") };
    b.add_bool(o, "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints", tr != "NO");
    let mut group = vec![];
    if el.find("constraints").is_some() {
        let (arr, cons) = constraints_block(b, el, o, id_map, where_, None, None, None)?;
        b.add_ref(o, "UIViewAutolayoutConstraints", arr);
        group.push(cons);
    }
    // hugging / compression default to 250 per axis
    let hug = format!("{{{}, {}}}", el.get("horizontalHuggingPriority").unwrap_or("250"), el.get("verticalHuggingPriority").unwrap_or("250"));
    b.add_str(o, "UIViewContentHuggingPriority", &hug);
    if let Some(h) = el.get("horizontalCompressionResistancePriority") {
        b.add_str(o, "UIViewContentCompressionResistancePriority", &format!("{{{h}, {}}}", el.get("verticalCompressionResistancePriority").unwrap_or("750")));
    }
    view_tail(b, o);
    let text = attr(el, "text", where_)?;
    let t = localizable(b, text, id_key(el, "text"));
    b.add_ref(o, "UIText", t);
    if el.has("adjustsFontForContentSizeCategory") {
        b.add_bool(o, "UIAdjustsFontForContentSizeCategory", false);
    }
    let font = build_font(b, sub(el, "fontDescription", where_)?, where_)?;
    b.add_ref(o, "UIFont", font);
    let tc = match el.find("color[@key='textColor']") {
        None => build_color(b, "labelColor", where_, None)?,
        Some(c) => color_el(b, Some(c), where_, res)?,
    };
    b.add_ref(o, "UITextColor", tc);
    b.add_geom(o, "UIShadowOffset", &[0.0, -1.0]);
    // adjustsFontSizeToFit absent: the defaults UIAdjustsFontSizeToFit=false and UIMinimumFontSize (8.5, or an explicit
    // minimumFontSize); explicitly NO: nothing
    if !el.has("adjustsFontSizeToFit") {
        b.add_bool(o, "UIAdjustsFontSizeToFit", false);
        b.add_f32(o, "UIMinimumFontSize", pf(Some(el.get("minimumFontSize").unwrap_or("8.5")))?);
    }
    if let Some(nol) = el.get("numberOfLines").filter(|n| *n != "1") {
        b.add_i8(o, "UINumberOfLines", pi(Some(nol))?);
    }
    if let Some(lbm) = el.get("lineBreakMode").filter(|l| *l != "tailTruncation") {
        let Some(m) = get(&LINE_BREAK_MODES, lbm) else { refuse!("<label> lineBreakMode={} not supported ({where_})", repr_str(lbm)) };
        b.add_i8(o, "UILineBreakMode", m);
    }
    let ta = el.get("textAlignment").unwrap_or("left");
    let Some(a) = get(&TEXT_ALIGNMENTS, ta) else { refuse!("<label> textAlignment={} not supported ({where_})", repr_str(ta)) };
    b.add_i8(o, "UITextAlignment", a);
    if let Some(msf) = el.get("minimumScaleFactor") {
        b.add_f32(o, "UIMinimumScaleFactor", pf(Some(msf))?);
    } else if let Some(mfs) = el.get("minimumFontSize") {
        // the legacy minimumFontSize also gives a scale factor: over the point size, as a float
        let Some(ps) = sub(el, "fontDescription", where_)?.get("pointSize") else { refuse!("<label> minimumFontSize without a font pointSize ({where_})") };
        let (n, d) = (pf(Some(mfs))?, pf(Some(ps))?);
        if d == 0.0 {
            return crash("float division by zero");
        }
        b.add_f32(o, "UIMinimumScaleFactor", n / d);
    }
    if el.has("adjustsLetterSpacingToFitWidth") {
        b.add_bool(o, "UIAdjustsLetterSpacingToFit", false);
    }
    if let Some(p) = el.get("preferredMaxLayoutWidth") {
        b.add_f32(o, "UIPreferredMaxLayoutWidth", pf(Some(p))?);
    }
    b.add_bool(o, "UIDisableUpdateTextColorOnTraitCollectionChange", el.find("nil[@key='textColor']").is_some());
    if let Some(cls) = cls {
        b.add_str(o, "UIClassName", &cls);
        b.add_str(o, "UIOriginalClassName", "UILabel");
    }
    Ok((o, group))
}

/// A <label> inside a tableViewCellContentView: UITableViewLabel
fn cell_label(b: &mut B, el: &El, where_: &str, res: Option<&Res>, role: &str) -> R<usize> {
    check_shape(el, where_, Some("cell-label"))?;
    let o = b.new_obj("UITableViewLabel");
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    if let Some(m) = el.get("multipleTouchEnabled") {
        b.add_bool(o, "UIMultipleTouchEnabled", m != "YES");
    }
    b.add_bool(o, "UIAutoresizeSubviews", false);
    let cm = attr(el, "contentMode", where_)?;
    let Some(m) = get(&CONTENT_MODES, cm) else { refuse!("<label> contentMode={} not supported ({where_})", repr_str(cm)) };
    b.add_i8(o, "UIContentMode", m);
    if el.has("insetsLayoutMarginsFromSafeArea") {
        b.add_i8(o, "UIViewInsetsLayoutMarginsFromSafeArea", 0);
    }
    view_tail(b, o);
    let text = attr(el, "text", where_)?;
    let t = localizable(b, text, id_key(el, "text"));
    b.add_ref(o, "UIText", t);
    if el.has("adjustsFontForContentSizeCategory") {
        b.add_bool(o, "UIAdjustsFontForContentSizeCategory", false);
    }
    let font = build_font(b, sub(el, "fontDescription", where_)?, where_)?;
    b.add_ref(o, "UIFont", font);
    let tc = match el.find("color[@key='textColor']").and_then(|c| c.get("systemColor")) {
        Some(sc) => build_color(b, sc, where_, res)?,
        None => build_color(b, "labelColor", where_, None)?,
    };
    b.add_ref(o, "UITextColor", tc);
    if let Some(sc) = el.find("color[@key='highlightedColor']").and_then(|c| c.get("systemColor")) {
        let hc = build_color(b, sc, where_, res)?;
        b.add_ref(o, "UIHighlightedColor", hc);
    }
    b.add_geom(o, "UIShadowOffset", &[0.0, -1.0]);
    let ta = attr(el, "textAlignment", where_)?;
    let Some(a) = get(&TEXT_ALIGNMENTS, ta) else { refuse!("<label> textAlignment={} not supported ({where_})", repr_str(ta)) };
    b.add_i8(o, "UITextAlignment", a);
    // the cell's textLabel gets true, the detailTextLabel false
    b.add_bool(o, "UIDisableUpdateTextColorOnTraitCollectionChange", role == "text");
    Ok(o)
}

/// A tableViewCellContentView: (view, kids, per-kid tail groups, events, pairs)
#[allow(clippy::type_complexity)]
fn content_view<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: Option<&'a Res>, roles: &[(&str, &str)], id_map: &mut Ids<'a>) -> R<(usize, Vec<usize>, Vec<Vec<usize>>, Vec<Ev>, Pairs<'a>)> {
    check_shape(el, where_, None)?;
    let o = b.new_obj("UITableViewCellContentView");
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    let subs = b.array("NSMutableArray", &[]);
    b.add_ref(o, "UISubviews", subs);
    b.add_bool(o, "UIDeepDrawRect", false);
    if let Some(m) = el.get("multipleTouchEnabled") {
        b.add_bool(o, "UIMultipleTouchEnabled", m != "YES");
    }
    b.add_bool(o, "UIAutoresizeSubviews", false);
    let cm = attr(el, "contentMode", where_)?;
    let Some(m) = get(&CONTENT_MODES, cm) else { refuse!("<tableViewCellContentView> contentMode={} not supported ({where_})", repr_str(cm)) };
    b.add_i8(o, "UIContentMode", m);
    if let Some(cs) = el.get("clipsSubviews") {
        b.add_bool(o, "UIClipsToBounds", cs != "YES");
    }
    let Some(sv) = el.find("subviews") else { refuse!("<tableViewCellContentView> has no subviews ({where_})") };
    let referenced = constraint_items(el);
    let (mut kids, mut tail, mut events, mut pairs) = (vec![], vec![], vec![], vec![]);
    for child in &sv.kids {
        let cid = child.get("id");
        match child.tag.as_str() {
            "label" => {
                let role = roles.iter().find(|(id, _)| Some(*id) == cid).map(|(_, r)| *r);
                match role {
                    Some(r) => {
                        kids.push(cell_label(b, child, where_, res, r)?);
                        if child.find("constraints").is_some() {
                            refuse!("<label> with constraints not supported ({where_})");
                        }
                    }
                    None => {
                        let (k, g) = build_label(b, child, where_, res, id_map)?;
                        kids.push(k);
                        tail.extend(g);
                    }
                }
                pairs.extend(uda_pairs(child, *kids.last().unwrap()));
            }
            "switch" => {
                let (k, ev) = build_switch(b, child, where_, id_map, res)?;
                kids.push(k);
                events.extend(ev);
            }
            "slider" => {
                let (k, g, ev) = build_slider(b, child, where_, id_map, res)?;
                kids.push(k);
                tail.extend(g);
                events.extend(ev);
            }
            "imageView" | "stackView" | "textField" | "button" | "view" | "scrollView" => {
                let k = build_subview(b, child, where_, res, id_map, &referenced)?;
                kids.push(k.obj);
                tail.extend(k.groups);
                tail.extend(k.deferred);
                events.extend(k.events);
                pairs.extend(k.pairs);
            }
            t => refuse!("unsupported subview <{t}> in contentView ({where_})"),
        }
        set_id(id_map, child, *kids.last().unwrap());
    }
    kids.iter().for_each(|k| b.push(subs, *k));
    if el.find("constraints").is_some() {
        let (arr, cons) = constraints_block(b, el, o, id_map, where_, None, None, None)?;
        b.add_ref(o, "UIViewAutolayoutConstraints", arr);
        tail.insert(0, cons);
    }
    if el.has("preservesSuperviewLayoutMargins") {
        b.add_bool(o, "UIViewPreservesSuperviewMargins", false);
        b.add_i8(o, "UIViewPreservesSpecificSuperviewMargins", 15);
    }
    if el.has("insetsLayoutMarginsFromSafeArea") {
        b.add_i8(o, "UIViewInsetsLayoutMarginsFromSafeArea", 0);
    }
    view_tail(b, o);
    Ok((o, kids, tail, events, pairs))
}

/// What a table view cell returns
pub struct Cell<'a> {
    pub obj: usize,
    pub decode: Vec<usize>,
    pub outlets: Vec<(String, usize)>,
    pub events: Vec<Ev>,
    pub pairs: Pairs<'a>,
    pub cv: usize,
    pub kids: Vec<usize>,
}

/// <tableViewCell>: UITableViewCell, or UIClassSwapper for a custom class
pub fn build_cell<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: Option<&'a Res>, id_map: &mut Ids<'a>) -> R<Cell<'a>> {
    check_shape(el, where_, None)?;
    let [_, _, w, h] = frame(el)?;
    // the shell: the cell and its subviews array with the view keys before the contentView subtree
    let plain = !el.has("customClass");
    let o = b.new_obj(if plain { "UITableViewCell" } else { "UIClassSwapper" });
    let subs = b.array("NSMutableArray", &[]);
    add_frame(b, o, el)?;
    b.add_ref(o, "UISubviews", subs);
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIOpaque", false);
    b.add_bool(o, "UIAutoresizeSubviews", false);
    if let Some(cs) = el.get("clipsSubviews") {
        b.add_bool(o, "UIClipsToBounds", cs != "YES");
    }
    if el.has("preservesSuperviewLayoutMargins") {
        b.add_bool(o, "UIViewPreservesSuperviewMargins", false);
        b.add_i8(o, "UIViewPreservesSpecificSuperviewMargins", 15);
    }
    view_tail(b, o);
    let Some(cv_el) = el.find("tableViewCellContentView[@key='contentView']") else { refuse!("<tableViewCell> has no contentView ({where_})") };
    let mut roles = vec![];
    if let Some(t) = el.get("textLabel").filter(|t| !t.is_empty()) {
        roles.push((t, "text"));
    }
    if let Some(d) = el.get("detailTextLabel").filter(|t| !t.is_empty()) {
        roles.push((d, "detail"));
    }
    // creation order: contentView subtree, separator, then the swapper's own strings
    set_id(id_map, el, o);
    let (cv, kids, tail, kevents, kpairs) = content_view(b, cv_el, where_, res, &roles, id_map)?;
    // Apple synthesizes the separator: a 1 pt view at the cell bottom
    let sep = b.new_obj("_UITableViewCellSeparatorView");
    b.add_geom(sep, "UIBounds", &[0.0, 0.0, w - 8.0, 1.0]);
    b.add_geom(sep, "UICenter", &[8.0 + (w - 8.0) / 2.0, h - 0.5]);
    b.add_bool(sep, "UIDeepDrawRect", false);
    b.add_bool(sep, "UIOpaque", false);
    b.add_bool(sep, "UIAutoresizeSubviews", false);
    view_tail(b, sep);
    b.push(subs, cv);
    b.push(subs, sep);
    let (bgview, plain_color) = system_background(b, el, w, h, where_)?;
    // reuse identifier, class name, original class name
    let reuse = el.get("reuseIdentifier").filter(|r| !r.is_empty()).map(|r| b.string(r));
    let names = match el.get("customClass").filter(|c| !c.is_empty()) {
        None => {
            if reuse.is_some() {
                refuse!("<tableViewCell> plain cell with reuseIdentifier not supported ({where_})");
            }
            None
        }
        Some(_) => {
            let mangled = swift_class(&b.ctx, el).unwrap();
            Some((b.string(&mangled), b.string("UITableViewCell")))
        }
    };
    // style keys
    if let (false, Some(r)) = (plain, reuse) {
        b.add_ref(o, "UIReuseIdentifier", r);
    }
    let style = el.get("style").unwrap_or("IBUITableViewCellStyleDefault");
    let Some(s) = get(&[("IBUITableViewCellStyleDefault", 0), ("IBUITableViewCellStyleValue1", 1), ("IBUITableViewCellStyleSubtitle", 2), ("IBUITableViewCellStyleValue2", 3)], style) else {
        refuse!("<tableViewCell> style={} not supported ({where_})", repr_str(style))
    };
    if s != 0 {
        b.add_i8(o, "UITableViewCellStyle", s);
    }
    let acc = el.get("accessoryType").unwrap_or("none");
    let Some(a) = get(&[("none", 0), ("disclosureIndicator", 1), ("detailDisclosureButton", 2), ("checkmark", 3), ("disclosureButton", 4)], acc) else {
        refuse!("<tableViewCell> accessoryType={} not supported ({where_})", repr_str(acc))
    };
    if a != 0 {
        b.add_i8(o, "UIAccessoryType", a);
    }
    if el.get("selectionStyle") == Some("none") {
        b.add_i8(o, "UISelectionStyle", 0);
    } else if plain {
        refuse!("<tableViewCell> plain cell needs selectionStyle=none ({where_})");
    }
    b.add_f32(o, "UIIndentationWidth", pf(Some(el.get("indentationWidth").unwrap_or("10")))?);
    // view references
    match bgview {
        Some(v) => b.add_ref(o, "UISystemBackgroundView", v),
        None => b.add_nil(o, "UISystemBackgroundView"),
    }
    b.add_nil(o, "UIContentConfigurationView");
    b.add_ref(o, "UIContentView", cv);
    for (key, attr_name) in [("UITextLabel", "textLabel"), ("UIDetailTextLabel", "detailTextLabel")] {
        match el.get(attr_name).filter(|v| !v.is_empty()) {
            Some(id) => {
                let Some(&t) = id_map.get(id) else { return crash(format!("KeyError: {}", repr_str(id))) };
                b.add_ref(o, key, t);
            }
            None => b.add_nil(o, key),
        }
    }
    b.add_nil(o, "UIImageView");
    match names {
        Some((c, orig)) => {
            b.add_ref(o, "UIClassName", c);
            b.add_ref(o, "UIOriginalClassName", orig);
        }
        None if !plain => return crash("'NoneType' object has no attribute 'idx'"),
        None => {}
    }
    if el.get("selectionStyle") == Some("none") {
        b.insert(o, 3, "UIBackgroundColor", Val::Ref(plain_color.unwrap()));
        b.insert(o, 4, "UIDidEncodeCompatibilityBackgroundColor", Val::False);
    }
    // decode order: cell, contentView, detail label, text label, the other kids, then the tail groups
    let mut decode = vec![o, cv];
    for a in ["detailTextLabel", "textLabel"] {
        if let Some(id) = el.get(a).filter(|v| !v.is_empty()) {
            decode.push(id_map[id]);
        }
    }
    for k in &kids {
        if !decode.contains(k) {
            decode.push(*k);
        }
    }
    tail.iter().for_each(|g| decode.extend(g));
    // connections: the contentView's events are already in canonical [selector, source, destination, eventType] order
    let mut outlets = vec![];
    let mut events: Vec<Ev> = kevents;
    if let Some(conns) = el.find("connections") {
        for oc in conns.findall("outlet") {
            let prop = oc.get("property").filter(|p| !p.is_empty());
            let dst = oc.get("destination").and_then(|d| id_map.get(d).copied());
            let (Some(prop), Some(dst)) = (prop, dst) else { refuse!("<tableViewCell> unparsable outlet {} ({where_})", repr_dict(&oc.attrs)) };
            outlets.push((prop.to_string(), dst));
        }
        for ac in conns.findall("action") {
            events.push(make_event(P::s(ac.get("selector")), P::O(o), P::s(ac.get("destination")), P::s(ac.get("eventType"))));
        }
    }
    let mut pairs = uda_pairs(el, o);
    pairs.extend(kpairs);
    Ok(Cell { obj: o, decode, outlets, events, pairs, cv, kids })
}

/// selectionStyle="none" cells (and all plain cells) carry a synthesized system background: (view, plain color)
fn system_background(b: &mut B, el: &El, w: f64, h: f64, where_: &str) -> R<(Option<usize>, Option<usize>)> {
    if el.get("selectionStyle") != Some("none") && el.has("customClass") {
        return Ok((None, None));
    }
    let plain = build_color(b, "tableCellPlainBackgroundColor", where_, None)?;
    let v = b.new_obj("_UISystemBackgroundView");
    b.add_geom(v, "UIBounds", &[0.0, 0.0, w, h.ceil()]);
    b.add_geom(v, "UICenter", &[w / 2.0, h.ceil() / 2.0]);
    b.add_bool(v, "UIDeepDrawRect", false);
    b.add_bool(v, "UIOpaque", false);
    b.add_bool(v, "UIAutoresizeSubviews", false);
    view_tail(b, v);
    let cfg = b.new_obj("UIBackgroundConfiguration");
    background_keys(b, cfg, 0.0, plain, None, (1, 11))?;
    b.add_ref(v, "configurationAPI", cfg);
    Ok((Some(v), Some(plain)))
}

/// UIBackgroundConfiguration's keys: a table cell's (stroke made here, strokes customized) or a button's (`stroke`
/// given: the same clear color, strokes not customized, width 1)
pub fn background_keys(b: &mut B, cfg: usize, radius: f64, bg: usize, stroke: Option<usize>, styles: (i64, i64)) -> R<()> {
    let cell = stroke.is_none();
    b.add_nil(cfg, "customView");
    b.add_bool(cfg, "hasCustomized-customView", true);
    b.add_f64(cfg, "cornerRadius", radius);
    b.add_bool(cfg, "hasCustomized-cornerRadius", true);
    b.add_i8(cfg, "maskedCorners", 15);
    b.add_bool(cfg, "hasCustomized-maskedCorners", true);
    b.add_ref(cfg, "backgroundColor", bg);
    b.add_bool(cfg, "hasCustomized-backgroundColor", true);
    b.add_i8(cfg, "backgroundColorTransformerIdentifier", 0);
    b.add_bool(cfg, "hasCustomized-backgroundColorTransformerIdentifier", true);
    b.add_nil(cfg, "visualEffect");
    b.add_bool(cfg, "hasCustomized-visualEffect", true);
    b.add_nil(cfg, "visualEffectGroupName");
    b.add_bool(cfg, "hasCustomized-visualEffectGroupName", true);
    b.add_i8(cfg, "visualEffectblurClippingMode", 0);
    b.add_nil(cfg, "image");
    b.add_bool(cfg, "hasCustomized-image", true);
    b.add_i8(cfg, "imageContentMode", 0);
    b.add_bool(cfg, "hasCustomized-imageContentMode", true);
    b.add_str(cfg, "backgroundInsets", "{0, 0, 0, 0}");
    b.add_bool(cfg, "hasCustomized-backgroundInsets", true);
    b.add_i8(cfg, "edgesAddingLayoutMarginsToBackgroundInsets", 0);
    b.add_bool(cfg, "hasCustomized-edgesAddingLayoutMarginsToBackgroundInsets", true);
    let stroke = match stroke {
        Some(s) => s,
        None => build_color(b, "clearColor", "", None)?,
    };
    b.add_ref(cfg, "strokeColor", stroke);
    b.add_bool(cfg, "hasCustomized-strokeColor", cell);
    b.add_i8(cfg, "strokeColorTransformerIdentifier", 0);
    b.add_bool(cfg, "hasCustomized-strokeColorTransformerIdentifier", true);
    b.add_f64(cfg, "strokeWidth", if cell { 0.0 } else { 1.0 });
    b.add_bool(cfg, "hasCustomized-strokeWidth", cell);
    b.add_f64(cfg, "strokeOutset", 0.0);
    b.add_bool(cfg, "hasCustomized-strokeOutset", true);
    b.add_i8(cfg, "strokeLocation", 0);
    b.add_i8(cfg, "defaultStyle", styles.0);
    b.add_i8(cfg, "defaultStyle_v2", styles.1);
    Ok(())
}

/// A document's <resources>: systemColor and namedColor component tables
pub fn color_resources(doc: &El, path: &str) -> R<Res> {
    let mut res = Res::default();
    let spec = |sc: &El| -> R<Spec> {
        let Some(col) = sc.find("color") else { refuse!("{path}: resource {} has no color", repr_opt(sc.get("name"))) };
        let f = |k| col.get(k).and_then(crate::dev::py::float);
        if let (Some(r), Some(g), Some(bl), Some(a)) = (f("red"), f("green"), f("blue"), f("alpha")) {
            return Ok(Spec::Rgba(r, g, bl, a));
        }
        match (f("white"), f("alpha")) {
            (Some(w), Some(a)) => Ok(Spec::White(w, a)),
            _ => refuse!("{path}: unparsable resource {}", repr_opt(sc.get("name"))),
        }
    };
    if let Some(r) = doc.find("resources") {
        for sc in r.findall("systemColor") {
            res.system.push((sc.get("name").unwrap_or("").into(), spec(sc)?));
        }
        for nc in r.findall("namedColor") {
            res.named.push((nc.get("name").unwrap_or("").into(), spec(nc)?));
        }
    }
    Ok(res)
}

// ---------------------------------------------------------------- constraints

/// NSMultiplier for multiplier="1/3" or "0.5", only when it is not 1 and there is a second item: a float widened to a
/// double
fn add_multiplier(b: &mut B, o: usize, el: &El) -> R<()> {
    let (Some(m), true) = (el.get("multiplier"), el.has("secondItem")) else { return Ok(()) };
    let (num, den) = m.split_once('/').unwrap_or((m, ""));
    let v = if den.is_empty() {
        pf(Some(num))?
    } else {
        let d = pf(Some(den))?;
        if d == 0.0 {
            return crash("float division by zero");
        }
        pf(Some(num))? / d
    };
    let v = f32_of(v);
    if v != 1.0 {
        b.add_f64(o, "NSMultiplier", v);
    }
    Ok(())
}

fn item(id_map: &Ids, id: &str) -> R<usize> {
    id_map.get(id).copied().map_or_else(|| crash(format!("KeyError: {}", repr_str(id))), Ok)
}

fn build_constraint(b: &mut B, el: &El, owner: usize, id_map: &Ids, where_: &str) -> R<usize> {
    let o = b.new_obj("NSLayoutConstraint");
    let first = match el.get("firstItem").filter(|f| !f.is_empty()) {
        Some(f) => item(id_map, f)?,
        None => owner,
    };
    b.add_ref(o, "NSFirstItem", first);
    let Some(fa) = el.get("firstAttribute") else { refuse!("<constraint> missing firstAttribute ({where_})") };
    b.add_i8(o, "NSFirstAttributeV2", attr_num(fa));
    b.add_i8(o, "NSFirstAttribute", num(ATTRIBUTES, margin_base(fa)).unwrap_or(0));
    if let Some(r) = relation(el) {
        b.add_i8(o, "NSRelation", r);
    }
    add_multiplier(b, o, el)?;
    let sa = el.get("secondAttribute");
    if let Some(second) = el.get("secondItem") {
        let s = item(id_map, second)?;
        b.add_ref(o, "NSSecondItem", s);
        let Some(sa) = sa else { refuse!("<constraint> secondItem without secondAttribute ({where_})") };
        b.add_i8(o, "NSSecondAttributeV2", attr_num(sa));
        b.add_i8(o, "NSSecondAttribute", num(ATTRIBUTES, margin_base(sa)).unwrap_or(0));
    }
    // margin attributes carry a legacy NSConstant: the offset in the pre-margin space (default margins are 8 pt; a
    // margin on the second item resolves +8 for leading/top and -8 for trailing/bottom, on the first item the sign flips)
    let off = |a: Option<&str>| match a {
        Some("leadingMargin" | "topMargin") => 8.0,
        Some("bottomMargin" | "trailingMargin") => -8.0,
        _ => 0.0,
    };
    let (fo, so) = (off(Some(fa)), off(sa));
    let margin = fo != 0.0 || so != 0.0;
    let legacy = so - fo;
    if el.get("symbolic") == Some("YES") {
        b.add_str(o, "NSSymbolicConstant", "NSSpace");
        b.add_bool(o, "NSShouldBeArchived", false);
    } else if let Some(c) = el.get("constant") {
        let c = pf(Some(c))?;
        b.add_f64(o, "NSConstantV2", c);
        b.add_bool(o, "NSShouldBeArchived", false);
        b.add_f64(o, "NSConstant", if margin { c + legacy } else { c });
    } else if margin {
        b.add_bool(o, "NSShouldBeArchived", false);
        b.add_f64(o, "NSConstant", legacy);
    } else {
        b.add_bool(o, "NSShouldBeArchived", false);
    }
    Ok(o)
}

/// RELATIONS.get(): an unknown relation is no NSRelation, like "equal"
fn relation(el: &El) -> Option<i64> {
    match el.get("relation") {
        Some("greaterThanOrEqual") => Some(1),
        Some("lessThanOrEqual") => Some(-1),
        _ => None,
    }
}

/// Apple's order of a view's constraints (ibtool 27.0 probes). Each constraint belongs to its first item, or to its
/// second when the first is the owner view. Layout-guide groups come first, then view groups by the distance of the
/// item's frame origin from (0, 0), then by x. Inside a group: constraints to the owner view first (by the item's
/// attribute), then the rest by the group item's attribute; ties by relation (<=, >=, =), then by the other item's
/// subview index.
const OWNER_ORDER: [&str; 8] = ["width", "height", "centerX", "centerY", "trailing", "leading", "bottom", "top"];
const OTHER_ORDER: [&str; 8] = ["centerX", "trailing", "leading", "centerY", "bottom", "top", "width", "height"];

fn rel_order(c: &El) -> R<f64> {
    match c.get("relation").unwrap_or("equal") {
        "lessThanOrEqual" => Ok(0.0),
        "greaterThanOrEqual" => Ok(1.0),
        "equal" => Ok(2.0),
        r => crash(format!("KeyError: {}", repr_str(r))),
    }
}

fn collect_descendant_layout<'e>(
    view: &'e El,
    ox: f64,
    oy: f64,
    depth: usize,
    guides: &mut Vec<Option<&'e str>>,
    index: &mut Vec<(Option<&'e str>, f64)>,
    origin: &mut Vec<(Option<&'e str>, (f64, f64))>,
) -> R<()> {
    for g in view.findall("viewLayoutGuide") {
        let gid = g.get("id");
        if depth == 0 {
            guides.push(gid);
        } else if !guides.contains(&gid) {
            guides.push(gid);
        }
    }
    if let Some(subs) = view.find("subviews") {
        for (i, sv) in subs.kids.iter().enumerate() {
            let sid = sv.get("id");
            if depth == 0 {
                index.retain(|(k, _)| *k != sid);
                index.push((sid, i as f64));
            } else if !index.iter().any(|(k, _)| *k == sid) {
                index.push((sid, (index.len() + i) as f64));
            }
            let local_xy = if let Some(r) = sv.find("rect[@key='frame']") {
                Some((pf(r.get("x"))?, pf(r.get("y"))?))
            } else if FRAMELESS_TAGS.contains(&sv.tag.as_str()) {
                Some((0.0, 0.0))
            } else {
                None
            };
            if let Some((x, y)) = local_xy {
                let xy = (ox + x, oy + y);
                if depth == 0 {
                    origin.retain(|(k, _)| *k != sid);
                    origin.push((sid, xy));
                } else if !origin.iter().any(|(k, _)| *k == sid) {
                    origin.push((sid, xy));
                }
                collect_descendant_layout(sv, xy.0, xy.1, depth + 1, guides, index, origin)?;
            } else {
                collect_descendant_layout(sv, ox, oy, depth + 1, guides, index, origin)?;
            }
        }
    }
    Ok(())
}

pub fn constraint_order<'e>(view: &'e El, cons: Vec<&'e El>, where_: &str) -> R<Vec<&'e El>> {
    let owner = view.get("id");
    let mut guides: Vec<Option<&str>> = vec![];
    let mut index: Vec<(Option<&str>, f64)> = vec![];
    let mut origin: Vec<(Option<&str>, (f64, f64))> = vec![];
    collect_descendant_layout(view, 0.0, 0.0, 0, &mut guides, &mut index, &mut origin)?;
    let idx = |k: Option<&str>| index.iter().find(|(i, _)| *i == k).map(|(_, v)| *v);
    let org = |k: Option<&str>| origin.iter().find(|(i, _)| *i == k).map(|(_, v)| *v);
    let mut keyed = vec![];
    for c in cons {
        let first = if c.has("firstItem") { c.get("firstItem") } else { owner };
        let second = c.get("secondItem");
        let (fa, sa) = (c.get("firstAttribute"), c.get("secondAttribute"));
        let guide_item = guides.contains(&first) && second.is_some() && !guides.contains(&second) && second != owner;
        let (attr, other): (Option<&str>, Option<&str>);
        let gkey: [f64; 3] = if guide_item {
            // guide-firstItem constraints precede the origin-view group; ties use the item-side attribute
            (attr, other) = (sa, second);
            if org(second) == Some((0.0, 0.0)) {
                [1.0, 0.0, 0.0]
            } else {
                [0.0, 0.0, 0.0]
            }
        } else {
            let item;
            (item, attr, other) = if second.is_none() {
                (first, fa, None)
            } else if first == owner {
                // owner-first: sort by the other side's attribute with the margin wrapper unwrapped
                (second, sa.map(margin_base), first)
            } else {
                (first, fa, second)
            };
            if guides.contains(&item) {
                [1.0, 0.0, 0.0]
            } else if let Some((x, y)) = org(item) {
                [1.0, x.hypot(y), x]
            } else if item == owner && other.is_none() {
                [1.0, 0.0, 0.0]
            } else {
                refuse!("constraint {}: no frame for item {}; Apple's order unknown ({where_})", c.get("id").unwrap_or("None"), repr_opt(item))
            }
        };
        let oattr = if guide_item {
            sa
        } else if second.is_none() {
            None
        } else if first == owner {
            fa
        } else {
            sa
        };
        let rel = rel_order(c)?;
        // a constraint to the owner view sorts with the owner constraints, by the item's attribute
        let key = if other == owner {
            let Some(p) = attr.and_then(|a| OWNER_ORDER.iter().position(|o| *o == a)) else {
                refuse!("constraint {}: {}/{} to the owner view; Apple's order unknown ({where_})", c.get("id").unwrap_or("None"), attr.unwrap_or("None"), oattr.unwrap_or("None"))
            };
            [gkey[0], gkey[1], gkey[2], 0.0, p as f64, 0.0, 0.0]
        } else {
            let pos = |a: Option<&str>| a.and_then(|a| OTHER_ORDER.iter().position(|o| *o == a));
            let (Some(p), true) = (pos(attr), oattr.is_none() || pos(oattr).is_some()) else {
                refuse!("constraint {}: attribute {}/{}; Apple's order unknown ({where_})", c.get("id").unwrap_or("None"), attr.unwrap_or("None"), oattr.unwrap_or("None"))
            };
            let other_idx = if guide_item { 0.0 } else { idx(other).unwrap_or(-1.0) };
            [gkey[0], gkey[1], gkey[2], 1.0, p as f64, rel, other_idx]
        };
        keyed.push((key, c));
    }
    keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(keyed.into_iter().map(|(_, c)| c).collect())
}

/// A view's own <constraints> as its UIViewAutolayoutConstraints: its constraint group (none without constraints)
pub fn own_constraints(b: &mut B, el: &El, o: usize, id_map: &mut Ids, where_: &str) -> R<Vec<Vec<usize>>> {
    if el.find("constraints").is_none() {
        return Ok(vec![]);
    }
    let (arr, cons) = constraints_block(b, el, o, id_map, where_, None, None, None)?;
    b.add_ref(o, "UIViewAutolayoutConstraints", arr);
    Ok(vec![cons])
}

/// How a storyboard guide reference is made: the real safe-area guide, made on first use
pub type Guides = Vec<(Option<String>, usize)>;

/// A view's <constraints>: (NSMutableArray shell, constraint objects) in Apple's order. `guides` maps safe-area guide
/// ids to their owning view (storyboard scenes); `rel_int` overrides NSRelation's width; `cell_const` (prototype
/// archives) puts NSShouldBeArchived between NSConstantV2 and NSConstant. Every constraint with an XML `id` is
/// registered in `id_map` so outlets on enclosing views or prototype cells can target nested constraints.
#[allow(clippy::too_many_arguments)]
pub fn constraints_block(
    b: &mut B,
    view: &El,
    owner: usize,
    id_map: &mut Ids,
    where_: &str,
    guides: Option<&mut (Guides, Option<usize>)>,
    rel_int: Option<bool>,
    cell_const: Option<bool>,
) -> R<(usize, Vec<usize>)> {
    let cell_const = cell_const.unwrap_or(b.cell_const);
    let rel64 = rel_int.unwrap_or(cell_const);
    let arr = b.array("NSMutableArray", &[]);
    let els = constraint_order(view, view.find("constraints").unwrap().findall("constraint"), where_)?;
    let mut cons = vec![];
    let mut guides = guides;
    let plain = guides.is_none() && rel_int.is_none() && !cell_const;
    for c in els {
        if plain {
            let o = build_constraint(b, c, owner, id_map, where_)?;
            set_id(id_map, c, o);
            cons.push(o);
            continue;
        }
        let o = b.new_obj("NSLayoutConstraint");
        let mut end = |b: &mut B, which: Option<&str>, key: &str| -> R<()> {
            if let Some(g) = guides.as_deref_mut() {
                if g.0.iter().any(|(id, _)| id.as_deref() == which) {
                    let r = guide_ref(b, g);
                    b.add_ref(o, key, r);
                    return Ok(());
                }
            }
            let t = match which.filter(|w| !w.is_empty() || key == "NSSecondItem") {
                Some(w) => item(id_map, w)?,
                None => owner,
            };
            b.add_ref(o, key, t);
            Ok(())
        };
        end(b, c.get("firstItem"), "NSFirstItem")?;
        let Some(fa) = c.get("firstAttribute") else { refuse!("<constraint> missing firstAttribute ({where_})") };
        b.add_i8(o, "NSFirstAttributeV2", attr_num(fa));
        b.add_i8(o, "NSFirstAttribute", num(ATTRIBUTES, margin_base(fa)).unwrap_or(0));
        if let Some(r) = relation(c) {
            b.add(o, "NSRelation", if rel64 { Val::I64(r) } else { Val::I8(r) });
        }
        add_multiplier(b, o, c)?;
        if let Some(second) = c.get("secondItem") {
            end(b, Some(second), "NSSecondItem")?;
            let Some(sa) = c.get("secondAttribute") else { refuse!("<constraint> secondItem without secondAttribute ({where_})") };
            b.add_i8(o, "NSSecondAttributeV2", attr_num(sa));
            b.add_i8(o, "NSSecondAttribute", num(ATTRIBUTES, margin_base(sa)).unwrap_or(0));
        }
        let off = |a: Option<&str>| match a {
            Some("leadingMargin" | "topMargin") => 8.0,
            Some("bottomMargin" | "trailingMargin") => -8.0,
            _ => 0.0,
        };
        let (fo, so) = (off(Some(fa)), off(c.get("secondAttribute")));
        let margin = fo != 0.0 || so != 0.0;
        let legacy = so - fo;
        if c.get("symbolic") == Some("YES") {
            b.add_str(o, "NSSymbolicConstant", "NSSpace");
            b.add_bool(o, "NSShouldBeArchived", false);
        } else if let Some(k) = c.get("constant") {
            let k = pf(Some(k))?;
            b.add_f64(o, "NSConstantV2", k);
            b.add_bool(o, "NSShouldBeArchived", false);
            b.add_f64(o, "NSConstant", if margin { k + legacy } else { k });
        } else if margin {
            b.add_bool(o, "NSShouldBeArchived", false);
            b.add_f64(o, "NSConstant", legacy);
        } else {
            b.add_bool(o, "NSShouldBeArchived", false);
        }
        set_id(id_map, c, o);
        cons.push(o);
    }
    cons.iter().for_each(|c| b.push(arr, *c));
    Ok((arr, cons))
}

/// The real safe-area guide of a view, made on first reference: the owning view, four system constraints
/// (top / left / bottom / right) made inline
pub fn guide_ref(b: &mut B, g: &mut (Guides, Option<usize>)) -> usize {
    if let Some(made) = g.1 {
        return made;
    }
    let owner = g.0[0].1;
    let gd = b.new_obj("UILayoutGuide");
    b.add_ref(gd, "UILayoutGuideOwningView", owner);
    b.add_str(gd, "UILayoutGuideIdentifier", "UIViewSafeAreaLayoutGuide");
    b.add_bool(gd, "UILayoutGuideOwningViewIsLocked", false);
    b.add_bool(gd, "UILayoutGuideShouldBeArchived", false);
    b.add_bool(gd, "UILayoutGuideAllowsNegativeDimensions", false);
    let arr = b.array("NSArray", &[]);
    b.add_ref(gd, "UILayoutGuideSystemConstraints", arr);
    for (ident, flip) in [("top", false), ("left", false), ("bottom", true), ("right", true)] {
        let c = b.new_obj("NSLayoutConstraint");
        let n = num(ATTRIBUTES, ident).unwrap();
        let (f, s) = if flip { (owner, gd) } else { (gd, owner) };
        b.add_ref(c, "NSFirstItem", f);
        b.add_i8(c, "NSFirstAttributeV2", n);
        b.add_i8(c, "NSFirstAttribute", n);
        b.add_ref(c, "NSSecondItem", s);
        b.add_i8(c, "NSSecondAttributeV2", n);
        b.add_i8(c, "NSSecondAttribute", n);
        b.add_bool(c, "NSShouldBeArchived", true);
        b.add_str(c, "NSLayoutIdentifier", &format!("UIViewSafeAreaLayoutGuide-{ident}"));
        b.push(arr, c);
    }
    g.1 = Some(gd);
    gd
}

// ---------------------------------------------------------------- runtime attributes

/// <userDefinedRuntimeAttributes> -> UINibKeyValuePair objects (each pair made before its value)
pub fn uda_build(b: &mut B, el: &El, target: usize, res: Option<&Res>) -> R<Vec<usize>> {
    let Some(u) = el.find("userDefinedRuntimeAttributes") else { return Ok(vec![]) };
    let mut pairs = vec![];
    for a in u.findall("userDefinedRuntimeAttribute") {
        let (t, kp) = (a.get("type"), a.get("keyPath"));
        let w = format!("userDefinedRuntimeAttribute {}", repr_opt(kp));
        let unsupported = match t {
            Some("color") | Some("number") | Some("boolean") | Some("string") | Some("image") => false,
            _ => true,
        };
        if unsupported && super::lenient_shape() {
            continue;
        }
        let p = b.new_obj("UINibKeyValuePair");
        let v = match t {
            Some("color") => color_el(b, a.find("color[@key='value']"), &w, res)?,
            Some("image") => {
                let name = attr(a, "value", &w)?;
                if a.get("catalog") == Some("system") {
                    b.image_placeholder(name)
                } else {
                    b.image_nib(name, false)
                }
            }
            Some("number") => {
                let v = b.new_obj("NSNumber");
                if let Some(iv) = a.find("integer[@key='value']") {
                    let n = pi(Some(attr(iv, "value", &w)?))?;
                    b.add_int_fit(v, "NS.intval", n);
                } else if let Some(rv) = a
                    .find("real[@key='value']")
                    .or_else(|| a.find("double[@key='value']"))
                    .or_else(|| a.find("float[@key='value']"))
                {
                    let d = pf(Some(attr(rv, "value", &w)?))?;
                    b.add_f64(v, "NS.dblval", d);
                } else {
                    refuse!("{w}: number needs <integer> or <real>");
                }
                v
            }
            Some("boolean") => {
                let v = b.new_obj("NSNumber");
                b.add_i8(v, "NS.intval", (a.get("value") == Some("YES")) as i64);
                v
            }
            Some("string") => b.string(attr(a, "value", &w)?),
            _ => refuse!("unsupported userDefinedRuntimeAttribute type {} ({})", repr_opt(t), kp.unwrap_or("None")),
        };
        b.add_ref(p, "UIObject", target);
        b.add_ref(p, "UIValue", v);
        let Some(kp) = kp else { return crash("'NoneType' object has no attribute 'encode'") };
        b.add_str(p, "UIKeyPath", kp);
        pairs.push(p);
    }
    Ok(pairs)
}

/// Deferred (element, target): Apple encodes the pairs and their values after the connections
pub fn uda_pairs(el: &El, target: usize) -> Vec<(&El, usize)> {
    if el.find("userDefinedRuntimeAttributes").is_some() {
        vec![(el, target)]
    } else {
        vec![]
    }
}

// ---------------------------------------------------------------- controls

fn does_not_translate(b: &mut B, o: usize, el: &El, in_cons: bool) {
    if el.get("translatesAutoresizingMaskIntoConstraints") == Some("NO") && (in_cons || el.find("constraints").is_some()) {
        b.add_bool(o, "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints", false);
    }
}

#[allow(clippy::type_complexity)]
fn build_text_field(b: &mut B, el: &El, where_: &str, id_map: &mut Ids, in_cons: bool) -> R<(usize, Vec<Vec<usize>>, Vec<(usize, String, usize)>, Vec<(usize, String, String)>, Vec<Ev>)> {
    check_shape(el, where_, None)?;
    let cls = swift_class(&b.ctx, el);
    let o = b.new_obj(if cls.is_some() { "UIClassSwapper" } else { "UITextField" });
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    if let Some(h) = el.get("hidden") {
        b.add_bool(o, "UIHidden", h != "YES");
    }
    if let Some(cs) = el.get("clipsSubviews") {
        b.add_bool(o, "UIClipsToBounds", cs != "YES");
    }
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    does_not_translate(b, o, el, in_cons);
    let group = own_constraints(b, el, o, id_map, where_)?;
    hugging(b, o, el, where_)?;
    view_tail(b, o);
    let ha = el.get("contentHorizontalAlignment").unwrap_or("center");
    if ha != "center" {
        if ha != "left" {
            refuse!("<textField> contentHorizontalAlignment={} not supported ({where_})", repr_str(ha));
        }
        b.add_i8(o, "UIContentHorizontalAlignment", 1);
    }
    if el.has("adjustsFontForContentSizeCategory") {
        b.add_bool(o, "UIAdjustsFontForContentSizeCategory", false);
    }
    let font = build_font(b, sub(el, "fontDescription", where_)?, where_)?;
    b.add_ref(o, "UIFont", font);
    if let Some(ph) = el.get("placeholder") {
        let p = localizable(b, ph, id_key(el, "placeholder"));
        b.add_ref(o, "UIPlaceholder", p);
    }
    let ta = el.get("textAlignment");
    let a = match ta {
        Some(t) => match get(&TEXT_ALIGNMENTS, t) {
            Some(a) => a,
            None => refuse!("<textField> textAlignment={} not supported ({where_})", repr_str(t)),
        },
        None => 0,
    };
    b.add_i8(o, "UITextAlignment", a);
    let tc = build_color(b, "labelColor", where_, None)?;
    b.add_ref(o, "UITextColor", tc);
    b.add_bool(o, "UIAdjustsFontSizeToFit", false);
    let min_fs = match el.get("minimumFontSize") {
        Some(s) => pf(Some(s))?,
        None => 17.0,
    };
    b.add_f32(o, "UIMinimumFontSize", min_fs);
    b.add_geom(o, "UIClearButtonOffset", &[3.0, 1.0]);
    if let Some(act) = el.find("*[@key='textInputTraits']").and_then(|t| t.get("autocapitalizationType")) {
        let code = match act {
            "none" => 0,
            "words" => 1,
            "sentences" => 2,
            "allCharacters" => 3,
            other => refuse!("<textInputTraits> autocapitalizationType={} not supported ({where_})", repr_str(other)),
        };
        if code != 0 {
            b.add_i8(o, "UIAutocapitalizationType", code);
        }
    }
    b.add_bool(o, "UIDisableTextColorUpdateOnTraitCollectionChange", false);
    if let Some(cls) = cls {
        b.add_str(o, "UIClassName", &cls);
        b.add_str(o, "UIOriginalClassName", "UITextField");
    }
    let (mut outlets, mut pending_outlets, mut events) = (vec![], vec![], vec![]);
    if let Some(conns) = el.find("connections") {
        for oc in conns.findall("outlet") {
            let Some(prop) = oc.get("property").filter(|p| !p.is_empty()) else { continue };
            let Some(dst_id) = oc.get("destination").filter(|d| !d.is_empty()) else { continue };
            if let Some(&dst) = id_map.get(dst_id) {
                outlets.push((o, prop.to_string(), dst));
            } else {
                pending_outlets.push((o, prop.to_string(), dst_id.to_string()));
            }
        }
        for ac in conns.findall("action") {
            let sel = attr(ac, "selector", where_)?;
            events.push(make_event(P::s(Some(sel)), P::O(o), P::s(Some(attr(ac, "destination", where_)?)), P::s(ac.get("eventType"))));
        }
    }
    Ok((o, group, outlets, pending_outlets, events))
}

/// <button>: UIButton, or UIClassSwapper for a custom class. Returns (obj, constraint groups, events).
fn build_button(b: &mut B, el: &El, where_: &str, res: Option<&Res>, id_map: &mut Ids, in_cons: bool) -> R<(usize, Vec<Vec<usize>>, Vec<Ev>)> {
    check_shape(el, where_, None)?;
    let custom = el.get("customClass").is_some_and(|c| !c.is_empty());
    let o = b.new_obj(if custom { "UIClassSwapper" } else { "UIButton" });
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    if let Some(h) = el.get("hidden") {
        b.add_bool(o, "UIHidden", h != "YES");
    }
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    if let Some(t) = el.find("color[@key='tintColor']") {
        let c = color_el(b, Some(t), where_, res)?;
        b.add_ref(o, "UITintColor", c);
    }
    does_not_translate(b, o, el, in_cons);
    let group = own_constraints(b, el, o, id_map, where_)?;
    hugging(b, o, el, where_)?;
    view_tail(b, o);
    if el.get("enabled") == Some("NO") {
        b.add_bool(o, "UIDisabled", false);
    }
    if el.get("selected") == Some("YES") {
        b.add_bool(o, "UISelected", false);
    }
    if el.get("highlighted") == Some("YES") {
        b.add_bool(o, "UIHighlighted", false);
    }
    let stateful = b.array("NSMutableDictionary", &[]);
    for st in el.findall("state") {
        let skey = attr(st, "key", where_)?;
        let Some(sv) = get(&BUTTON_STATES, skey) else { refuse!("<button> state {} not supported ({where_})", repr_str(skey)) };
        let num = b.state_num(sv);
        let content = b.new_obj("UIButtonContent");
        if let Some(title) = st.get("title") {
            if skey != "normal" {
                refuse!("<button> title on state {} not supported ({where_})", repr_str(skey));
            }
            let t = localizable(b, title, id_key(el, "normalTitle"));
            b.add_ref(content, "UITitle", t);
        }
        if let Some(tc) = st.find("color[@key='titleColor']") {
            let c = color_el(b, Some(tc), where_, res)?;
            b.add_ref(content, "UITitleColor", c);
        }
        b.push(stateful, num);
        b.push(stateful, content);
    }
    b.add_ref(o, "UIButtonStatefulContent", stateful);
    b.add_bool(o, "UIAdjustsImageWhenHighlighted", false);
    b.add_bool(o, "UIAdjustsImageWhenDisabled", false);
    if !custom {
        if let Some(bt) = el.get("buttonType") {
            if bt != "system" {
                refuse!("<button> buttonType={} not supported ({where_})", repr_str(bt));
            }
            b.add_i8(o, "UIButtonType", 1);
        }
    }
    let fd = el.find("fontDescription[@key='fontDescription']");
    let default = El { tag: "fontDescription".into(), attrs: vec![("type".into(), "system".into()), ("pointSize".into(), "18".into())], ..Default::default() };
    let font = build_font(b, fd.unwrap_or(&default), where_)?;
    b.add_ref(o, "UIFont", font);
    for (xml_key, nib_key) in [
        ("contentEdgeInsets", "UIContentEdgeInsets"),
        ("titleEdgeInsets", "UITitleEdgeInsets"),
        ("imageEdgeInsets", "UIImageEdgeInsets"),
    ] {
        if let Some(inset) = el.find(&format!("inset[@key='{xml_key}']")) {
            if custom && xml_key == "imageEdgeInsets" {
                refuse!("<button> imageEdgeInsets on customClass button not supported ({where_})");
            }
            let f = |k: &str| pf(Some(inset.get(k).unwrap_or("0.0")));
            // UIEdgeInsets (top, left, bottom, right)
            b.add_geom(o, nib_key, &[f("minY")?, f("minX")?, f("maxY")?, f("maxX")?]);
        }
    }
    b.add_nil(o, "UIButtonConfiguration");
    if custom {
        b.add_str(o, "UIClassName", &swift_class(&b.ctx, el).unwrap());
        b.add_str(o, "UIOriginalClassName", "UIButton");
    }
    let mut events = vec![];
    if let Some(conns) = el.find("connections") {
        for ac in conns.findall("action") {
            let sel = attr(ac, "selector", where_)?;
            events.push(make_event(P::s(Some(sel)), P::O(o), P::s(Some(attr(ac, "destination", where_)?)), P::s(ac.get("eventType"))));
        }
    }
    Ok((o, group, events))
}

/// <stackView>: UIStackView
fn build_stack_view<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: Option<&'a Res>, id_map: &mut Ids<'a>) -> R<Kid<'a>> {
    check_shape(el, where_, None)?;
    let axis = match el.get("axis").unwrap_or("horizontal") {
        "horizontal" => 0,
        "vertical" => 1,
        v => refuse!("<stackView> axis={} not supported ({where_})", repr_str(v)),
    };
    let dist = match el.get("distribution").unwrap_or("fill") {
        "fill" => 0,
        "fillEqually" => 1,
        "fillProportionally" => 2,
        "equalSpacing" => 3,
        "equalCentering" => 4,
        v => refuse!("<stackView> distribution={} not supported ({where_})", repr_str(v)),
    };
    let align = match el.get("alignment").unwrap_or("fill") {
        "fill" => 0,
        "leading" | "top" => 1,
        "firstBaseline" => 2,
        "center" => 3,
        "trailing" | "bottom" => 4,
        "lastBaseline" => 5,
        v => refuse!("<stackView> alignment={} not supported ({where_})", repr_str(v)),
    };
    let o = b.new_obj("UIStackView");
    set_id(id_map, el, o);
    let subs = b.array("NSMutableArray", &[]);
    add_frame(b, o, el)?;
    b.add_ref(o, "UISubviews", subs);
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    if el.get("translatesAutoresizingMaskIntoConstraints") == Some("NO") {
        b.add_bool(o, "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints", false);
    }
    b.add_geom(o, "UIViewLayoutMargins", &[0.0, 0.0, 0.0, 0.0]);
    view_tail(b, o);
    let (mut kids, mut outlets, mut pending_outlets, mut events, mut pairs, mut groups) = (vec![], vec![], vec![], vec![], vec![], vec![]);
    let mut referenced = constraint_items(el);
    let mut allmap = id_map.clone();
    for child in el.find("subviews").map(|s| &s.kids[..]).unwrap_or(&[]) {
        if let Some(id) = child.get("id").filter(|i| !i.is_empty()) {
            referenced.push(id); // arranged: the flag is always stored
        }
        let k = build_subview(b, child, where_, res, &mut allmap, &referenced)?;
        kids.push(k.obj);
        groups.extend(k.groups);
        outlets.extend(k.outlets);
        pending_outlets.extend(k.pending_outlets);
        events.extend(k.events);
        pairs.extend(k.pairs);
        if !k.deferred.is_empty() {
            groups.extend(k.deferred);
        }
    }
    kids.iter().for_each(|k| b.push(subs, *k));
    // the arranged array is made after the arranged subviews
    let arranged = b.array("NSArray", &kids);
    b.add_ref(o, "UIStackViewArrangedSubviews", arranged);
    b.add_i8(o, "UIStackViewAxis", axis);
    b.add_i8(o, "UIStackViewDistribution", dist);
    b.add_i8(o, "UIStackViewAlignment", align);
    if let Some(s) = el.get("spacing") {
        b.add_f64(o, "UIStackViewSpacing", pf(Some(s))?);
    }
    b.add_bool(o, "UIStackViewBaselineRelative", true);
    b.add_bool(o, "UIStackViewLayoutMarginsRelative", true);
    for (k, v) in allmap {
        id_map.insert(k, v);
    }
    let mut still_pending = vec![];
    for (src, prop, dst_id) in pending_outlets {
        if let Some(&dst) = id_map.get(&dst_id) {
            outlets.push((src, prop, dst));
        } else {
            still_pending.push((src, prop, dst_id));
        }
    }
    let group = own_constraints(b, el, o, id_map, where_)?;
    // arranged kids decode after this stack's constraint group
    if !kids.is_empty() {
        groups.push(kids);
    }
    Ok(Kid { obj: o, groups: group, outlets, pending_outlets: still_pending, events, pairs, deferred: groups })
}

fn build_image_view(b: &mut B, el: &El, where_: &str, id_map: &mut Ids, res: Option<&Res>, in_cons: bool) -> R<(usize, Vec<Vec<usize>>)> {
    check_shape(el, where_, Some("imageView"))?;
    let o = b.new_obj("UIImageView");
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIOpaque", false);
    if let Some(u) = el.get("userInteractionEnabled") {
        b.add_bool(o, "UIUserInteractionDisabled", u != "NO");
    }
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    if let Some(cm) = el.get("contentMode").filter(|c| *c != "scaleToFill") {
        let Some(m) = get(&CONTENT_MODES, cm) else { refuse!("<imageView> contentMode={} not supported ({where_})", repr_str(cm)) };
        b.add_i8(o, "UIContentMode", m);
    }
    if let Some(cs) = el.get("clipsSubviews") {
        b.add_bool(o, "UIClipsToBounds", cs != "YES");
    }
    if let Some(t) = el.find("color[@key='tintColor']") {
        let c = color_el(b, Some(t), where_, res)?;
        b.add_ref(o, "UITintColor", c);
    }
    let tr = el.get("translatesAutoresizingMaskIntoConstraints");
    let has_cons = el.find("constraints").is_some();
    if let Some(tr) = tr.filter(|tr| *tr != "NO" || in_cons || has_cons) {
        b.add_bool(o, "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints", tr != "NO");
    }
    let mut group = vec![];
    if has_cons {
        let (arr, cons) = constraints_block(b, el, o, id_map, where_, None, None, None)?;
        b.add_ref(o, "UIViewAutolayoutConstraints", arr);
        group.push(cons);
    }
    hugging(b, o, el, where_)?;
    view_tail(b, o);
    if let Some(img) = el.get("image") {
        let p = if el.get("catalog") == Some("system") {
            b.image_placeholder(img)
        } else {
            b.image_nib(img, false)
        };
        b.add_ref(o, "UIImage", p);
    }
    Ok((o, group))
}

pub fn hugging(b: &mut B, o: usize, el: &El, where_: &str) -> R<()> {
    if el.has("horizontalHuggingPriority") {
        let hug = format!("{{{}, {}}}", attr(el, "horizontalHuggingPriority", where_)?, attr(el, "verticalHuggingPriority", where_)?);
        b.add_str(o, "UIViewContentHuggingPriority", &hug);
    }
    Ok(())
}

pub fn build_switch(b: &mut B<'_>, el: &El, where_: &str, id_map: &mut Ids, res: Option<&Res>) -> R<(usize, Vec<Ev>)> {
    check_shape(el, where_, Some("switch"))?;
    let o = b.new_obj("UISwitch");
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", 36);
    b.add_bool(o, "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints", el.get("translatesAutoresizingMaskIntoConstraints").unwrap_or("YES") != "NO");
    view_tail(b, o);
    b.add_bool(o, "UISwitchEnabled", false);
    if el.get("on") == Some("YES") {
        b.add_bool(o, "UISwitchOn", false);
    }
    if let Some(tint) = el.find("color[@key='onTintColor']") {
        let Some(n) = tint.get("name") else { refuse!("<switch> onTintColor must be a named color ({where_})") };
        let c = named_color(b, n, res, where_)?;
        b.add_ref(o, "UISwitchOnTintColor", c);
    }
    // a switch's frame is also applied through a key-value pair
    let [x, y, w, h] = frame(el)?;
    b.kv_pairs.push(Kv::Rect(o, format!("{{{{{}, {}}}, {{{}, {}}}}}", ibnum(x), ibnum(y), ibnum(w), ibnum(h))));
    let mut events = vec![];
    for ac in el.findall("connections/action") {
        if ac.get("eventType") != Some("valueChanged") {
            refuse!("<switch> action eventType {} not supported ({where_})", repr_opt(ac.get("eventType")));
        }
        events.push(make_event(P::s(ac.get("selector")), P::O(o), P::s(ac.get("destination")), P::s(ac.get("eventType"))));
    }
    Ok((o, events))
}

#[allow(clippy::type_complexity)]
pub fn build_slider(b: &mut B, el: &El, where_: &str, id_map: &mut Ids, res: Option<&Res>) -> R<(usize, Vec<Vec<usize>>, Vec<Ev>)> {
    check_shape(el, where_, Some("slider"))?;
    let cls = swift_class(&b.ctx, el);
    let o = b.new_obj(if cls.is_some() { "UIClassSwapper" } else { "UISlider" });
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", 36);
    b.add_bool(o, "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints", el.get("translatesAutoresizingMaskIntoConstraints").unwrap_or("YES") != "NO");
    let group = own_constraints(b, el, o, id_map, where_)?;
    b.add_str(o, "UIViewContentHuggingPriority", "{250, 250}");
    view_tail(b, o);
    for (k, a) in [("UIValue", "value"), ("UIMinValue", "minValue"), ("UIMaxValue", "maxValue")] {
        if let Some(v) = el.get(a) {
            b.add_f32(o, k, pf(Some(v))?);
        }
    }
    if let Some(t) = el.find("color[@key='thumbTintColor']") {
        let Some(n) = t.get("name") else { refuse!("<slider> thumbTintColor must be a named color ({where_})") };
        let c = named_color(b, n, res, where_)?;
        b.add_ref(o, "UIThumbTintColor", c);
    }
    b.add_i8(o, "UIBehavioralStyle", 0);
    if let Some(cls) = cls {
        b.add_str(o, "UIClassName", &cls);
        b.add_str(o, "UIOriginalClassName", "UISlider");
    }
    let mut events = vec![];
    for ac in el.findall("connections/action") {
        events.push(make_event(P::s(ac.get("selector")), P::O(o), P::s(ac.get("destination")), P::s(ac.get("eventType"))));
    }
    Ok((o, group, events))
}

/// IB's number text in rect strings: integral values without a fraction (293, 12, 51.5)
fn ibnum(v: f64) -> String {
    if v.is_finite() && v == v.trunc() {
        format!("{}", v as i64)
    } else {
        repr_f64(v)
    }
}

/// UIImageSymbolConfiguration for a <*SymbolConfiguration> child (by tag, or by key attribute)
pub fn symbol_config(b: &mut B, el: &El, key: &str, where_: &str) -> R<Option<usize>> {
    let Some(elc) = el.find(key).or_else(|| el.kids.iter().find(|e| e.get("key") == Some(key))) else { return Ok(None) };
    let (scale, weight) = (elc.get("scale"), elc.get("weight"));
    let short = key.rsplit('.').next().unwrap();
    if scale.is_some_and(|s| get(&SYMBOL_SCALES, s).is_none()) || weight.is_some_and(|w| w != "regular") || !elc.unknown_attrs(&["key", "scale", "weight"]).is_empty() {
        refuse!("<{short}> unsupported ({where_})");
    }
    if scale.is_none() && weight.is_none() {
        refuse!("<{short}> empty ({where_})");
    }
    let cfg = b.new_obj("UIImageSymbolConfiguration");
    if let Some(s) = scale {
        b.add_i8(cfg, "UISymbolScale", get(&SYMBOL_SCALES, s).unwrap());
    }
    if weight.is_some() {
        b.add_i8(cfg, "UISymbolWeight", 4);
    }
    Ok(Some(cfg))
}

/// An <imageReference>: UIImageNibPlaceholder (system symbols are 0 x 0, catalog images 1 x 1)
pub fn image_ref(b: &mut B, img: &El, where_: &str) -> R<usize> {
    let name = attr(img, "image", where_)?;
    let o = b.image_nib(name, img.get("catalog") == Some("system"));
    if let Some(s) = img.get("symbolScale") {
        let Some(n) = get(&SYMBOL_SCALES, s) else { refuse!("<imageReference> symbolScale={} unsupported ({where_})", repr_str(s)) };
        let cfg = b.new_obj("UIImageSymbolConfiguration");
        b.add_i8(cfg, "UISymbolScale", n);
        b.set(o, "UISymbolImageConfiguration", Val::Ref(cfg));
    }
    Ok(o)
}

// ---------------------------------------------------------------- xib documents

/// One iOS xib: placeholders, one top-level view / label / table cell, connections, runtime attributes
pub fn compile(ctx: &Ctx, doc: &El, path: &str) -> R<Vec<u8>> {
    // iOS.CocoaTouch.iPad: an iPad-only document from before universal storyboards; same objects, same output
    if !matches!(doc.get("targetRuntime"), Some("iOS.CocoaTouch" | "iOS.CocoaTouch.iPad")) {
        refuse!("{path}: targetRuntime {} is not iOS.CocoaTouch", repr_opt(doc.get("targetRuntime")));
    }
    let Some(objects) = doc.find("objects") else { refuse!("{path}: no <objects> element") };
    let res = color_resources(doc, path)?;
    let where_ = path.rsplit(['/', '\\']).next().unwrap_or(path).to_string();
    let mut b = B::new(ctx);
    let root = b.new_obj("NSObject");
    let top_array = b.new_obj("NSArray");
    let (mut tops, mut proxies) = (vec![], vec![]);
    let mut main: Option<(usize, Vec<usize>)> = None;
    let (mut outlets, mut events, mut pairs) = (vec![], vec![], vec![]);
    let mut root_ids: Ids = HashMap::new();
    for (i, el) in objects.kids.iter().enumerate() {
        let w = format!("{where_} object #{i}");
        if el.tag == "placeholder" {
            check_shape(el, &w, None)?;
            let ident = attr(el, "placeholderIdentifier", &w)?;
            if ident != "IBFilesOwner" && ident != "IBFirstResponder" {
                refuse!("unsupported placeholder {} ({w})", repr_str(ident));
            }
            let p = b.proxy(ident);
            tops.push(p);
            let key = if ident == "IBFilesOwner" { "-1" } else { "-2" };
            proxies.push((key, p));
            root_ids.insert(key.to_string(), p);
            continue;
        }
        if main.is_some() {
            refuse!("{path}: multiple top-level objects are not supported");
        }
        match el.tag.as_str() {
            "view" | "scrollView" => {
                let (o, decode, ol, ev, pr) = build_view(&mut b, el, &w, Some(&res), true, &mut root_ids)?;
                main = Some((o, decode));
                outlets = ol;
                events = ev;
                pairs = pr;
            }
            "label" => {
                let (o, g) = build_label(&mut b, el, &w, Some(&res), &mut root_ids)?;
                let mut decode = vec![o];
                g.into_iter().for_each(|grp| decode.extend(grp));
                main = Some((o, decode));
            }
            "tableViewCell" => {
                let c = build_cell(&mut b, el, &w, Some(&res), &mut root_ids)?;
                main = Some((c.obj, c.decode));
                outlets = c.outlets.into_iter().map(|(prop, dst)| (c.obj, prop, dst)).collect();
                events = c.events;
                pairs = c.pairs;
            }
            t => refuse!("unsupported element <{t}> ({w})"),
        }
    }
    let Some((main, decode)) = main else { refuse!("{path}: no top-level object") };
    let objects_array = b.new_obj("NSArray");
    // connections, then the shared empty array right after them
    let conn = if !outlets.is_empty() || !events.is_empty() {
        let arr = b.array("NSArray", &[]);
        let mut outlets = outlets;
        outlets.sort_by(|a, b| a.1.cmp(&b.1));
        for (src, prop, target) in outlets {
            let c = b.new_obj("UIRuntimeOutletConnection");
            b.add_str(c, "UILabel", &prop);
            b.add_ref(c, "UISource", src);
            b.add_ref(c, "UIDestination", target);
            b.push(arr, c);
        }
        for [sel, src, dst, ev] in sort_by_opt(&events, |e| match &e[0] {
            P::S(s) => s.clone(),
            P::O(_) => None,
        })? {
            let c = b.new_obj("UIRuntimeEventConnection");
            let P::S(Some(sel)) = sel else { return crash("'NoneType' object has no attribute 'encode'") };
            b.add_str(c, "UILabel", &sel);
            b.add_ref(c, "UISource", src.obj()?);
            let d = match &dst {
                P::S(Some(d)) => proxies.iter().find(|(k, _)| k == d).map(|(_, p)| *p).or_else(|| root_ids.get(d).copied()),
                _ => None,
            };
            let Some(d) = d else { refuse!("{where_}: unparsable connection destination {}", dst.repr()) };
            b.add_ref(c, "UIDestination", d);
            match &ev {
                P::S(None) => {}
                P::S(Some(e)) if get(&EVENT_MASKS, e).is_some() => b.add_int_fit(c, "UIEventMask", get(&EVENT_MASKS, e).unwrap()),
                _ => refuse!("{where_}: unsupported eventType {}", ev.repr()),
            }
            b.push(arr, c);
        }
        Some(arr)
    } else {
        None
    };
    // no connections: the root lists share one empty array
    let empty = b.array("NSArray", &[]);
    let kv = if pairs.is_empty() {
        None
    } else {
        let arr = b.array("NSArray", &[]);
        for (el, tgt) in pairs {
            for p in uda_build(&mut b, el, tgt, Some(&res))? {
                b.push(arr, p);
            }
        }
        Some(arr)
    };
    // UINibObjectsKey lists decode-order targets, not creation order
    let mut top_items = tops.clone();
    top_items.push(main);
    b.fill(top_array, &top_items);
    let mut obj_items = tops;
    obj_items.extend(decode);
    b.fill(objects_array, &obj_items);
    b.add_ref(root, "UINibTopLevelObjectsKey", top_array);
    b.add_ref(root, "UINibObjectsKey", objects_array);
    b.add_ref(root, "UINibConnectionsKey", conn.unwrap_or(empty));
    b.root_tail(root, empty, kv);
    b.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::ib::nib::Archive;

    #[test]
    fn standalone_table_view_cell_xib_subview_and_cell_actions_do_not_crash() {
        let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <tableViewCell contentMode="scaleToFill" selectionStyle="default" indentationWidth="10" customClass="ActionCell" id="cell-1">
            <rect key="frame" x="0.0" y="0.0" width="320" height="44"/>
            <autoresizingMask key="autoresizingMask"/>
            <tableViewCellContentView key="contentView" opaque="NO" clipsSubviews="YES" multipleTouchEnabled="YES" contentMode="center" tableViewCell="cell-1" id="cv-1">
                <rect key="frame" x="0.0" y="0.0" width="320" height="44"/>
                <autoresizingMask key="autoresizingMask"/>
                <subviews>
                    <button opaque="NO" contentMode="scaleToFill" contentHorizontalAlignment="center" contentVerticalAlignment="center" buttonType="system" lineBreakMode="middleTruncation" id="btn-1">
                        <rect key="frame" x="8" y="4" width="80" height="36"/>
                        <state key="normal" title="Go"/>
                        <connections>
                            <action selector="buttonTapped:" destination="cell-1" eventType="touchUpInside" id="act-btn"/>
                        </connections>
                    </button>
                    <slider opaque="NO" contentMode="scaleToFill" contentHorizontalAlignment="center" contentVerticalAlignment="center" value="0.5" minValue="0" maxValue="1" id="sl-1">
                        <rect key="frame" x="100" y="7" width="120" height="30"/>
                        <constraints>
                            <constraint firstAttribute="width" constant="120" id="sl-w"/>
                        </constraints>
                        <connections>
                            <action selector="sliderMoved:" destination="-1" eventType="valueChanged" id="act-sl"/>
                        </connections>
                    </slider>
                </subviews>
            </tableViewCellContentView>
            <connections>
                <action selector="cellAction:" destination="-1" eventType="touchUpInside" id="act-cell"/>
            </connections>
        </tableViewCell>
    </objects>
</document>"#;
        let doc = crate::dev::xmltree::parse(xib.as_bytes()).unwrap();
        let raw = compile(&Ctx::default(), &doc, "ActionCell.xib").expect("cell xib with subview + cell actions must compile without tuple crash");
        let arch = Archive::parse(&raw).unwrap();
        let event_count = arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIRuntimeEventConnection").count();
        assert_eq!(event_count, 3);
        assert!(arch.objects.iter().enumerate().any(|(i, _)| arch.class_of(*i) == "NSLayoutConstraint"));
    }
}
