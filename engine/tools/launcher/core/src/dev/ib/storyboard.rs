//! Storyboards: one nib per scene view and per view controller (navigation and split controllers hold their children),
//! table views with static sections or embedded prototype nibs, collection views with prototype cells, and the
//! .storyboardc's Info.plist, each in the object order of Apple's goldens
use super::nib::Val;
use super::xib::{
    self, add_frame, attr, autoresizing_mask, bounds_center, build_color, build_label, build_slider, check_shape, color_el, constraints_block, frame, get, image_ref, localizable, own_constraints,
    set_id, symbol_config, uda_build, view_tail, Cell, Guides, Ids, Res, ATTRIBUTES, CONTENT_MODES, EVENT_MASKS, FRAMELESS_TAGS,
};
use super::{crash, keyorder, pf, refuse, swift_class, Ctx, Fail, Kv, B, P, R};
use crate::dev::py::{repr_dict, repr_list, repr_opt, repr_str};
use crate::dev::xmltree::El;
use std::collections::HashMap;

/// An outlet: (label, source, destination, row position)
type Conn = (Option<String>, usize, usize, Option<(usize, usize)>);

/// A Python None among the string keys of a prototype's id map (its root may have no id)
const NONE_KEY: &str = "\0None";

/// A decode-list entry: an object, or a guide placeholder made when the list is written
#[derive(Clone, Copy)]
enum D {
    O(usize),
    Ph,
}

/// Where a scene's subtree reports what its nib needs
#[derive(Default)]
struct State<'a> {
    kid_decode: Vec<(usize, Vec<Vec<usize>>)>,
    vev: Vec<usize>,
    scroll_guides: Vec<&'a El>,
    extras: Vec<(&'a El, usize)>,
    owners: Vec<(&'a El, usize)>,
    legacy_root: Option<&'a El>,
    legacy_guides: Vec<&'a El>,
    legacy_guide_objs: Vec<usize>,
}

const DEVICE_SIZES: [(&str, (f64, f64)); 19] = [
    ("retina4", (320.0, 568.0)),
    ("retina4_0", (320.0, 480.0)),
    ("retina4_7", (375.0, 667.0)),
    ("retina5_5", (414.0, 736.0)),
    ("retina5_9", (320.0, 568.0)),
    ("retina6_1", (414.0, 896.0)),
    ("retina6_3", (393.0, 852.0)),
    ("retina6_5", (414.0, 896.0)),
    ("retina6_7", (428.0, 926.0)),
    ("retina6_9", (440.0, 956.0)),
    ("retina6_12", (393.0, 852.0)),
    ("ipad7_9", (744.0, 1133.0)),
    ("ipad9_7", (768.0, 1024.0)),
    ("ipad10_2", (810.0, 1080.0)),
    ("ipad10_5", (834.0, 1112.0)),
    ("ipad10_9", (820.0, 1180.0)),
    ("ipad11_0", (834.0, 1194.0)),
    ("ipad12_9", (1024.0, 1366.0)),
    ("ipad13_0", (1032.0, 1376.0)),
];

fn resolve_device_size(dev_el: Option<&El>, path: &str) -> R<Option<(f64, f64)>> {
    let Some(d) = dev_el else { return Ok(None) };
    let orient = d.get("orientation").unwrap_or("portrait");
    if !matches!(orient, "portrait" | "landscape") {
        refuse!("{path}: device {} unsupported", repr_dict(&d.attrs));
    }
    let Some((w, h)) = d.get("id").and_then(|i| get(&DEVICE_SIZES, i)) else {
        refuse!("{path}: device {} unsupported", repr_dict(&d.attrs));
    };
    Ok(Some(if orient == "landscape" { (h, w) } else { (w, h) }))
}
const VC_ORIGINAL_CLASS: [(&str, &str); 3] = [("viewController", "UIViewController"), ("tableViewController", "UITableViewController"), ("collectionViewController", "UICollectionViewController")];
const SPLIT_RELATIONSHIPS: [&str; 3] = ["masterViewController", "supplementaryViewController", "detailViewController"];
const BLUR_MATERIALS: [(&str, (i64, i64, i64)); 1] = [("systemUltraThinMaterial", (6, 4, 1))];
const LEGACY_GUIDE_IDENT: [(&str, &str); 2] = [("top", "_UIViewControllerTop"), ("bottom", "_UIViewControllerBottom")];
const ESTIMATED_ITEM_SIZE: &str = "{1.7976931348623157e+308, 1.7976931348623157e+308}";
/// Below iOS 17 a frameless scene view takes the default device's size
const PRE_17_SIZE: (f64, f64) = (393.0, 852.0);

fn id(el: &El) -> Option<&str> {
    el.get("id").filter(|i| !i.is_empty())
}

fn none(s: Option<&str>) -> &str {
    s.unwrap_or("None")
}

/// Apple stores UI* flags inverted: YES -> false; otherwise nothing
fn bool_key(b: &mut B, o: usize, el: &El, name: &str, key: &str) {
    if el.get(name) == Some("YES") {
        b.add_bool(o, key, false);
    }
}

fn translates(b: &mut B, o: usize, el: &El) {
    if let Some(tr) = el.get("translatesAutoresizingMaskIntoConstraints") {
        b.add_bool(o, "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints", tr != "NO");
    }
}

fn content_mode_or_crash(cm: &str) -> R<i64> {
    get(&CONTENT_MODES, cm).map_or_else(|| crash(format!("KeyError: {}", repr_str(cm))), Ok)
}

/// A decode-list placeholder for a guide Apple does not archive inline
fn guide_ph(b: &mut B) -> usize {
    let g = b.new_obj("UILayoutGuide");
    b.add_nil(g, "UILayoutGuideOwningView");
    b.add_str(g, "UILayoutGuideIdentifier", "");
    b.add_bool(g, "UILayoutGuideOwningViewIsLocked", true);
    b.add_bool(g, "UILayoutGuideShouldBeArchived", true);
    b.add_bool(g, "UILayoutGuideAllowsNegativeDimensions", true);
    g
}

fn fill_decode(b: &mut B, arr: usize, decode: &[D]) {
    b.add_bool(arr, "NSInlinedValue", false);
    for d in decode {
        let o = match d {
            D::O(o) => *o,
            D::Ph => guide_ph(b),
        };
        b.push(arr, o);
    }
}

fn outlet(b: &mut B, label: &str, src: usize, dst: usize) -> usize {
    let c = b.new_obj("UIRuntimeOutletConnection");
    b.add_str(c, "UILabel", label);
    b.add_ref(c, "UISource", src);
    b.add_ref(c, "UIDestination", dst);
    c
}

fn label_of(s: &Option<String>) -> R<&str> {
    s.as_deref().map_or_else(|| crash("'NoneType' object has no attribute 'encode'"), Ok)
}

/// `sorted()` of labels that may be None (comparing None raises)
fn sorted_labels(mut v: Vec<Option<String>>) -> R<Vec<Option<String>>> {
    if v.len() > 1 && v.iter().any(Option::is_none) {
        return crash("'<' not supported between instances of 'NoneType' and 'str'");
    }
    v.sort();
    Ok(v)
}

// ---------------------------------------------------------------- scene elements

/// Subview closures of one element: (kids, groups); each kid's (obj, groups) lands in state in completion order
fn build_kids<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: &'a Res, id_map: &mut Ids<'a>, st: &mut State<'a>) -> R<(Vec<usize>, Vec<Vec<usize>>)> {
    let (mut kids, mut groups) = (vec![], vec![]);
    for child in el.find("subviews").map(|s| &s.kids[..]).unwrap_or(&[]) {
        let (kid, kgroups) = scene_element(b, child, where_, res, id_map, st)?;
        kids.push(kid);
        groups.extend(kgroups.clone());
        st.kid_decode.push((kid, kgroups));
    }
    Ok((kids, groups))
}

/// One scene element: (obj, its own constraint group). Control events never leave a scene view (as before).
fn scene_element<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: &'a Res, id_map: &mut Ids<'a>, st: &mut State<'a>) -> R<(usize, Vec<Vec<usize>>)> {
    let cls = el.get("customClass").filter(|c| !c.is_empty());
    match el.tag.as_str() {
        "label" => {
            let (kid, g) = build_label(b, el, where_, Some(res), id_map)?;
            set_id(id_map, el, kid);
            Ok((kid, g))
        }
        "imageView" => scene_image_view(b, el, where_, res, id_map),
        "slider" => {
            let (o, g, _) = build_slider(b, el, where_, id_map, Some(res))?;
            Ok((o, g))
        }
        "button" => {
            let (kid, g) = scene_button(b, el, where_, id_map)?;
            set_id(id_map, el, kid);
            Ok((kid, g))
        }
        "visualEffectView" => Ok((visual_effect_view(b, el, where_, id_map, st)?, vec![])),
        "scrollView" => Ok((scroll_view(b, el, where_, id_map, st)?, vec![])),
        "collectionView" => Ok((collection_view(b, el, where_, res, id_map, st)?, vec![])),
        "view" => {
            let (o, legacy) = view_obj(b, el, where_, res, id_map, st, cls)?;
            let g = view_tails(b, el, o, id_map, where_, cls, &legacy)?;
            Ok((o, g))
        }
        t => refuse!("unsupported subview <{t}> ({where_})"),
    }
}

/// The view object of a plain-view scene element: frame, subviews, kids, legacy layout guides, background color.
/// Returns (obj, legacy guide constraints).
fn view_obj<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: &'a Res, id_map: &mut Ids<'a>, st: &mut State<'a>, cls: Option<&str>) -> R<(usize, Vec<usize>)> {
    let o = b.new_obj(if cls.is_some() { "UIClassSwapper" } else { "UIView" });
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    // the scene's legacy top/bottom layout guides live in its root view
    let legacy: Vec<&El> = if st.legacy_root.is_some_and(|r| std::ptr::eq(r, el)) { st.legacy_guides.clone() } else { vec![] };
    let (mut subs, mut slot) = (None, None);
    if el.find("subviews").is_some() || !legacy.is_empty() {
        let s = b.array("NSMutableArray", &[]);
        b.add_ref(o, "UISubviews", s);
        slot = Some(b.nvals(o));
        subs = Some(s);
    }
    let (kids, _) = build_kids(b, el, where_, res, id_map, st)?;
    if let Some(s) = subs {
        kids.iter().for_each(|k| b.push(s, *k));
    }
    let mut legacy_cons = vec![];
    for g_el in legacy {
        let (g, cons) = legacy_layout_guide(b, g_el, o, where_)?;
        b.push(subs.unwrap(), g);
        legacy_cons.extend(cons);
        st.legacy_guide_objs.push(g);
        set_id(id_map, g_el, g);
    }
    if let Some(color) = el.find("color[@key='backgroundColor']") {
        let c = color_el(b, Some(color), where_, Some(res))?;
        b.insert(o, slot.unwrap_or(2), "UIBackgroundColor", Val::Ref(c));
    }
    // the shared view keys after UISubviews
    b.add_bool(o, "UIDeepDrawRect", false);
    if el.get("opaque") != Some("NO") {
        b.add_bool(o, "UIOpaque", false);
    }
    bool_key(b, o, el, "hidden", "UIHidden");
    bool_key(b, o, el, "multipleTouchEnabled", "UIMultipleTouchEnabled");
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    if let Some(cm) = el.get("contentMode").filter(|c| *c != "scaleToFill") {
        let Some(m) = get(&CONTENT_MODES, cm) else { refuse!("<{}> contentMode={} not supported ({where_})", el.tag, repr_str(cm)) };
        b.add_i8(o, "UIContentMode", m);
    }
    if let Some(cs) = el.get("clipsSubviews") {
        b.add_bool(o, "UIClipsToBounds", cs != "YES");
    }
    if let Some(t) = el.find("color[@key='tintColor']") {
        let c = color_el(b, Some(t), where_, Some(res))?;
        b.add_ref(o, "UITintColor", c);
    }
    translates(b, o, el);
    Ok((o, legacy_cons))
}

/// Autolayout constraints, layout guides and the trailing view keys: the view's own constraint group
#[allow(clippy::too_many_arguments)]
fn view_tails<'a>(b: &mut B<'a>, el: &'a El, o: usize, id_map: &mut Ids<'a>, where_: &str, cls: Option<&str>, legacy: &[usize]) -> R<Vec<Vec<usize>>> {
    let mut group = vec![];
    let mut guides: (Guides, Option<usize>) = (vec![], None);
    if let Some(g) = el.find("viewLayoutGuide[@key='safeArea']") {
        // the real guide is archived only when a constraint references it; else only as a decode-list placeholder
        let gid = g.get("id");
        let referenced = el.find("constraints").is_some_and(|c| c.findall("constraint").iter().any(|c| c.get("firstItem") == gid || c.get("secondItem") == gid));
        if referenced {
            guides.0.push((gid.map(String::from), o));
        }
    }
    if el.find("constraints").is_some() {
        let (arr, cons) = constraints_block(b, el, o, id_map, where_, Some(&mut guides), None, None)?;
        // the guides' constraints come first in the view's list
        for (i, c) in legacy.iter().enumerate() {
            b.insert(arr, 1 + i, "UINibEncoderEmptyKey", Val::Ref(*c));
        }
        b.add_ref(o, "UIViewAutolayoutConstraints", arr);
        group.push(cons);
    } else if !legacy.is_empty() {
        let arr = b.array("NSMutableArray", legacy);
        b.add_ref(o, "UIViewAutolayoutConstraints", arr);
    }
    if let Some(g) = guides.1 {
        let garr = b.array("NSMutableArray", &[g]);
        b.add_ref(o, "UIViewLayoutGuides", garr);
    }
    if el.has("insetsLayoutMarginsFromSafeArea") {
        b.add_i8(o, "UIViewInsetsLayoutMarginsFromSafeArea", 0);
    }
    view_tail(b, o);
    if cls.is_some() {
        b.add_str(o, "UIClassName", &swift_class(&b.ctx, el).unwrap());
        b.add_str(o, "UIOriginalClassName", "UIView");
    }
    Ok(group)
}

/// One <viewControllerLayoutGuide> (pre-safe-area top/bottom guides): a hidden subview of the scene view with one
/// support constraint; the view carries three constraints per guide, which the guide lists as the ones to remove
fn legacy_layout_guide(b: &mut B, g_el: &El, view: usize, where_: &str) -> R<(usize, Vec<usize>)> {
    let kind = g_el.get("type");
    let Some(ident) = kind.and_then(|k| get(&LEGACY_GUIDE_IDENT, k)) else { refuse!("<viewControllerLayoutGuide> type={} not supported ({where_})", repr_opt(kind)) };
    if !g_el.unknown_attrs(&["type", "id"]).is_empty() || !g_el.kids.is_empty() {
        refuse!("<viewControllerLayoutGuide> has unsupported content ({where_})");
    }
    let g = b.new_obj("_UILayoutGuide");
    let own = b.new_obj("NSMutableArray");
    let support = b.new_obj("_UILayoutSupportConstraint");
    let ident = b.string(ident);
    let remove = b.new_obj("NSArray");
    let a = |n: &str| super::xib::num(ATTRIBUTES, n).unwrap();
    let constraint = |b: &mut B, first: usize, fa: &str, second: Option<(usize, &str)>| {
        let c = b.new_obj("NSLayoutConstraint");
        b.add_ref(c, "NSFirstItem", first);
        b.add_i8(c, "NSFirstAttributeV2", a(fa));
        b.add_i8(c, "NSFirstAttribute", a(fa));
        if let Some((s, sa)) = second {
            b.add_ref(c, "NSSecondItem", s);
            b.add_i8(c, "NSSecondAttributeV2", a(sa));
            b.add_i8(c, "NSSecondAttribute", a(sa));
        }
        b.add_bool(c, "NSShouldBeArchived", false);
        c
    };
    let cons = if kind == Some("top") {
        vec![constraint(b, g, "leading", Some((view, "leading"))), constraint(b, g, "top", Some((view, "top"))), constraint(b, g, "height", None)]
    } else {
        vec![constraint(b, g, "leading", Some((view, "leading"))), constraint(b, g, "height", None), constraint(b, view, "bottom", Some((g, "bottom")))]
    };
    b.add_bool(g, "UIDeepDrawRect", false);
    b.add_bool(g, "UIOpaque", false);
    b.add_bool(g, "UIHidden", false);
    b.add_bool(g, "UIAutoresizeSubviews", false);
    b.add_bool(g, "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints", false);
    b.add_ref(g, "UIViewAutolayoutConstraints", own);
    view_tail(b, g);
    b.add_ref(g, "_UILayoutGuideIdentifier", ident);
    b.add_ref(g, "_UILayoutGuideConstraintsToRemove", remove);
    b.fill(own, &[support]);
    b.add_ref(support, "NSFirstItem", g);
    b.add_i8(support, "NSFirstAttributeV2", a("width"));
    b.add_i8(support, "NSFirstAttribute", a("width"));
    b.add_bool(support, "NSShouldBeArchived", false);
    b.add(support, "NSPriority", Val::I16(999));
    b.fill(remove, &cons);
    Ok((g, cons))
}

/// Storyboard imageView: no UIOpaque unless frame-based; tint before DoesNotTranslate; image and symbol config last
fn scene_image_view(b: &mut B, el: &El, where_: &str, res: &Res, id_map: &mut Ids) -> R<(usize, Vec<Vec<usize>>)> {
    let o = b.new_obj("UIImageView");
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    // a frame-based image view (fixedFrame="YES", MAUI's splash) stores UIOpaque=false and no DoesNotTranslate
    let fixed = el.get("fixedFrame") == Some("YES");
    if fixed && el.get("opaque") != Some("NO") {
        b.add_bool(o, "UIOpaque", false);
    }
    if let Some(u) = el.get("userInteractionEnabled") {
        b.add_bool(o, "UIUserInteractionDisabled", u != "NO");
    }
    if let Some(m) = el.get("multipleTouchEnabled") {
        if el.has("userInteractionEnabled") {
            refuse!("<imageView> with both userInteractionEnabled and multipleTouchEnabled: Apple's key order unknown ({where_})");
        }
        b.add_bool(o, "UIMultipleTouchEnabled", m != "YES");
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
        let c = color_el(b, Some(t), where_, Some(res))?;
        b.add_ref(o, "UITintColor", c);
    }
    if !fixed {
        translates(b, o, el);
    }
    let group = own_constraints(b, el, o, id_map, where_)?;
    xib::hugging(b, o, el, where_)?;
    view_tail(b, o);
    if let Some(img) = el.find("imageReference[@key='image']") {
        let i = image_ref(b, img, where_)?;
        b.add_ref(o, "UIImage", i);
    } else if let Some(name) = el.get("image") {
        // an asset-catalog image named by attribute: a 1 x 1 placeholder whatever the <image> resource says
        if let Some(cat) = el.get("catalog") {
            refuse!("<imageView image=... catalog={}> not supported in a scene ({where_})", repr_str(cat));
        }
        let ph = b.image_nib(name, false);
        b.add_ref(o, "UIImage", ph);
    }
    if let Some(cfg) = symbol_config(b, el, "preferredSymbolConfiguration", where_)? {
        b.add_ref(o, "UIPreferredSymbolConfiguration", cfg);
    }
    Ok((o, group))
}

/// <button> with a plain buttonConfiguration
fn scene_button(b: &mut B, el: &El, where_: &str, id_map: &mut Ids) -> R<(usize, Vec<Vec<usize>>)> {
    if el.get("buttonType") != Some("system") {
        refuse!("<button> buttonType={} unsupported ({where_})", repr_opt(el.get("buttonType")));
    }
    let Some(cfg_el) = el.find("buttonConfiguration[@key='configuration']") else { refuse!("<button> needs buttonConfiguration ({where_})") };
    let st = el.find("state[@key='normal']");
    if st.is_none_or(|s| {
        let mut n = s.attr_names();
        n.sort();
        n != ["key", "title"]
    }) {
        refuse!("<button> state shape unsupported ({where_})");
    }
    let o = b.new_obj("UIButton");
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    translates(b, o, el);
    let group = own_constraints(b, el, o, id_map, where_)?;
    view_tail(b, o);
    b.add_bool(o, "UIAdjustsImageWhenHighlighted", false);
    b.add_bool(o, "UIAdjustsImageWhenDisabled", false);
    b.add_i8(o, "UIButtonType", 1);
    let style = cfg_el.get("style").unwrap_or("plain");
    let cfg = b.new_obj("UIButtonConfiguration");
    b.add_i8(cfg, "UIButtonConfigurationButtonStyle", 0);
    if style != "plain" {
        refuse!("buttonConfiguration style={} unsupported ({where_})", repr_str(style));
    }
    let bg = b.new_obj("UIBackgroundConfiguration");
    let clear = xib::clear_color(b, where_)?;
    xib::background_keys(b, bg, 17.0, clear, Some(clear), (0, 0))?;
    b.add_ref(cfg, "UIButtonConfigurationBackground", bg);
    for k in ["UIButtonConfigurationCornerStyle", "UIButtonConfigurationButtonSize", "UIButtonConfigurationMacIdiomStyle"] {
        b.add_i8(cfg, k, 0);
    }
    b.add_nil(cfg, "UIButtonConfigurationBaseBackgroundColor");
    if cfg_el.find("color[@key='baseForegroundColor']").and_then(|f| f.get("systemColor")) != Some("labelColor") {
        refuse!("<buttonConfiguration> baseForegroundColor unsupported ({where_})");
    }
    let fg = build_color(b, "labelColor", where_, None)?;
    b.add_ref(cfg, "UIButtonConfigurationBaseForegroundColor", fg);
    let Some(img) = cfg_el.find("imageReference[@key='image']") else { refuse!("<buttonConfiguration> needs an imageReference ({where_})") };
    let i = image_ref(b, img, where_)?;
    b.add_ref(cfg, "UIButtonConfigurationImage", i);
    match symbol_config(b, cfg_el, "preferredSymbolConfigurationForImage", where_)? {
        Some(s) => b.add_ref(cfg, "UIButtonConfigurationPreferredSymbolConfigurationForImage", s),
        None => b.add_nil(cfg, "UIButtonConfigurationPreferredSymbolConfigurationForImage"),
    }
    b.add_nil(cfg, "UIButtonConfigurationSymbolContentTransition");
    b.add_bool(cfg, "UIButtonConfigurationShowsActivityIndicator", true);
    for k in ["UIButtonConfigurationTitle", "UIButtonConfigurationSubtitle"] {
        let t = b.new_obj("NSAttributedString");
        b.add_str(t, "NSString", "");
        b.add_ref(cfg, k, t);
    }
    b.add_i8(cfg, "UIButtonConfigurationImagePlacement", 2);
    b.add_f32(cfg, "UIButtonConfigurationImagePadding", 0.0);
    b.add_f32(cfg, "UIButtonConfigurationTitlePadding", 1.0);
    b.add_i8(cfg, "UIButtonConfigurationTitleAlignment", 0);
    b.add_ref(o, "UIButtonConfiguration", cfg);
    if let Some(conns) = el.find("connections") {
        for ac in conns.findall("action") {
            attr(ac, "selector", where_)?;
            let et = ac.get("eventType").unwrap_or("touchUpInside");
            if get(&EVENT_MASKS, et).is_none() {
                refuse!("eventType {} unsupported ({where_})", repr_str(et));
            }
            attr(ac, "destination", where_)?;
        }
    }
    Ok((o, group))
}

/// <visualEffectView> with a material blur; its contentView's values from its own XML
fn visual_effect_view(b: &mut B, el: &El, where_: &str, id_map: &mut Ids, st: &mut State) -> R<usize> {
    if el.get("opaque") != Some("NO") {
        refuse!("<visualEffectView> needs opaque=NO ({where_})");
    }
    let Some(style) = el.find("blurEffect").and_then(|b| b.get("style")) else { refuse!("<visualEffectView> needs <blurEffect style=.../> ({where_})") };
    let Some((m, a, s)) = get(&BLUR_MATERIALS, style) else { refuse!("<blurEffect> style={} unsupported ({where_})", repr_str(style)) };
    let o = b.new_obj("UIVisualEffectView");
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    b.add_bool(o, "UIShouldNotAdaptToMaterials", false);
    b.add_bool(o, "UIClipsToBounds", el.get("clipsSubviews") != Some("YES"));
    translates(b, o, el);
    view_tail(b, o);
    let effect = b.new_obj("UIBlurEffect");
    b.add_i8(effect, "UIBlurEffectMaterialStyle", m);
    b.add_i8(effect, "UIBlurEffectAutomaticStyle", a);
    b.add_i8(effect, "UIBlurEffectStyle", s);
    b.add_ref(o, "UIVisualEffectViewEffect", effect);
    b.add_nil(o, "UIVisualEffectViewGroupName");
    let Some(content) = el.find("view[@key='contentView']") else { refuse!("<visualEffectView> has no contentView ({where_})") };
    let cv = b.new_obj("_UIVisualEffectContentView");
    set_id(id_map, content, cv);
    add_frame(b, cv, content)?;
    b.add_bool(cv, "UIDeepDrawRect", false);
    bool_key(b, cv, content, "multipleTouchEnabled", "UIMultipleTouchEnabled");
    b.add_bool(cv, "UIAutoresizeSubviews", false);
    b.add_i8(cv, "UIAutoresizingMask", autoresizing_mask(content, where_, 36)?);
    b.add_bool(cv, "UIShouldNotAdaptToMaterials", false);
    if let Some(cm) = content.get("contentMode").filter(|c| *c != "scaleToFill") {
        b.add_i8(cv, "UIContentMode", content_mode_or_crash(cm)?);
    }
    b.add_bool(cv, "UIClipsToBounds", content.get("clipsSubviews") != Some("YES"));
    if content.has("insetsLayoutMarginsFromSafeArea") {
        b.add_i8(cv, "UIViewInsetsLayoutMarginsFromSafeArea", 0);
    }
    view_tail(b, cv);
    b.add_ref(o, "UIVisualEffectViewContentView", cv);
    st.vev.push(cv);
    Ok(o)
}

/// <scrollView>: scroll keys, no delegate slot, its guides as decode-list placeholders only
fn scroll_view<'a>(b: &mut B, el: &'a El, where_: &str, id_map: &mut Ids, st: &mut State<'a>) -> R<usize> {
    let cls = el.get("customClass").filter(|c| !c.is_empty());
    let o = b.new_obj(if cls.is_some() { "UIClassSwapper" } else { "UIScrollView" });
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIOpaque", false);
    bool_key(b, o, el, "multipleTouchEnabled", "UIMultipleTouchEnabled");
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    b.add_bool(o, "UIClipsToBounds", el.get("clipsSubviews") != Some("YES"));
    translates(b, o, el);
    view_tail(b, o);
    b.add_i8(o, "UIScrollViewIndicatorInsetAdjustmentBehavior", 1);
    b.add_bool(o, "UIBouncesZoom", false);
    b.add_i8(o, "UIScrollViewContentInsetAdjustmentBehavior", 0);
    if cls.is_some() {
        b.add_str(o, "UIClassName", &swift_class(&b.ctx, el).unwrap());
        b.add_str(o, "UIOriginalClassName", "UIScrollView");
    }
    if el.find("viewLayoutGuide").is_some() {
        st.scroll_guides.push(el);
    }
    Ok(o)
}

fn flow_layout<'a>(b: &mut B<'a>, el: &'a El, where_: &str) -> R<usize> {
    check_shape(el, where_, None)?;
    let o = b.new_obj("UICollectionViewFlowLayout");
    if el.get("automaticEstimatedItemSize") == Some("YES") {
        b.pairs.push((None, o));
    }
    let line = el.get("minimumLineSpacing").map_or(Ok(10.0), |v| pf(Some(v)))?;
    if line != 10.0 {
        b.add_f32(o, "UILineSpacing", line);
    }
    if el.get("minimumInteritemSpacing").map_or(Ok(10.0), |v| pf(Some(v)))? != 10.0 {
        refuse!("<collectionViewFlowLayout> minimumInteritemSpacing unsupported ({where_})");
    }
    let Some(item) = el.find("size[@key='itemSize']") else { refuse!("<collectionViewFlowLayout> needs itemSize ({where_})") };
    b.add_geom(o, "UIItemSize", &[pf(item.get("width"))?, pf(item.get("height"))?]);
    let size = |s: &El| -> R<(f64, f64)> { Ok((pf(s.get("width"))?, pf(s.get("height"))?)) };
    let head = el.find("size[@key='headerReferenceSize']");
    if let Some(f) = el.find("size[@key='footerReferenceSize']") {
        if size(f)? != (0.0, 0.0) {
            refuse!("<collectionViewFlowLayout> footerReferenceSize unsupported ({where_})");
        }
    }
    if let Some(h) = head {
        let (w, hh) = size(h)?;
        if (w, hh) != (0.0, 0.0) {
            b.add_geom(o, "UIHeaderReferenceSize", &[w, hh]);
        }
    }
    if let Some(r) = el.get("sectionInsetReference") {
        if r != "safeArea" {
            refuse!("<collectionViewFlowLayout> sectionInsetReference={} unsupported ({where_})", repr_str(r));
        }
        b.add_i8(o, "UISectionInsetReference", 1);
    }
    if let Some(ins) = el.find("inset[@key='sectionInset']") {
        let f = |k: &str| pf(Some(ins.get(k).unwrap_or("0.0")));
        let (mx, my, xx, xy) = (f("minX")?, f("minY")?, f("maxX")?, f("maxY")?);
        if [mx, my, xx, xy].iter().any(|v| *v != 0.0) {
            b.add_geom(o, "UISectionInset", &[my, mx, xy, xx]);
        }
    }
    Ok(o)
}

/// <collectionView>: scroll keys, delegate slot, flow layout; prototypes compile to embedded archives
fn collection_view<'a>(b: &mut B<'a>, el: &'a El, where_: &str, res: &'a Res, id_map: &mut Ids, st: &mut State<'a>) -> R<usize> {
    check_shape(el, where_, None)?;
    if let Some(m) = el.get("dataMode").filter(|m| *m != "prototypes") {
        refuse!("<collectionView> dataMode={} unsupported ({where_})", repr_str(m));
    }
    let o = b.new_obj("UICollectionView");
    set_id(id_map, el, o);
    add_frame(b, o, el)?;
    if let Some(bg) = el.find("color[@key='backgroundColor']") {
        let c = color_el(b, Some(bg), where_, Some(res))?;
        b.add_ref(o, "UIBackgroundColor", c);
    }
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIOpaque", false);
    bool_key(b, o, el, "multipleTouchEnabled", "UIMultipleTouchEnabled");
    b.add_bool(o, "UIAutoresizeSubviews", false);
    b.add_i8(o, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    b.add_bool(o, "UIClipsToBounds", el.get("clipsSubviews") != Some("YES"));
    if let Some(t) = el.find("color[@key='tintColor']") {
        let c = color_el(b, Some(t), where_, Some(res))?;
        b.add_ref(o, "UITintColor", c);
    }
    translates(b, o, el);
    view_tail(b, o);
    b.add_i8(o, "UIScrollViewIndicatorInsetAdjustmentBehavior", 1);
    b.add_bool(o, "UIBouncesZoom", false);
    b.add_nil(o, "UIDelegate");
    b.add_i8(o, "UIScrollViewContentInsetAdjustmentBehavior", 0);
    if let Some(flow) = el.find("collectionViewFlowLayout[@key='collectionViewLayout']") {
        let f = flow_layout(b, flow, where_)?;
        b.add_ref(o, "UICollectionLayout", f);
        st.extras.push((el, f));
    }
    b.add_bool(o, "UIAllowsUserInitiatedMultipleSelection", false);
    let cells = el.find("cells");
    let header = el.find("collectionReusableView");
    if cells.is_some_and(|c| !c.kids.is_empty()) || header.is_some() {
        let cell_els = cells.map(|c| c.findall("collectionViewCell")).unwrap_or_default();
        let keys = cell_els.iter().map(|c| attr(c, "reuseIdentifier", where_)).collect::<R<Vec<_>>>()?;
        let ext_dict = |b: &mut B, keys: &[&str]| {
            let d = b.array("NSMutableDictionary", &[]);
            for k in keys {
                let s = b.string(k);
                b.push(d, s);
                let e = b.array("NSMutableDictionary", &[]);
                b.push(d, e);
            }
            d
        };
        let proto_ext = ext_dict(b, &keys);
        b.add_ref(o, "UICollectionViewCellPrototypeNibExternalObjects", proto_ext);
        let mut hkey = None;
        if let Some(h) = header {
            let k = format!("UICollectionElementKindSectionHeader/{}", attr(h, "reuseIdentifier", where_)?);
            let supp = ext_dict(b, &[&k]);
            b.add_ref(o, "UICollectionViewSupplementaryViewPrototypeNibExternalObjects", supp);
            hkey = Some(k);
        }
        let cell_dict = b.array("NSMutableDictionary", &[]);
        for (k, c) in keys.iter().zip(&cell_els) {
            let s = b.string(k);
            b.push(cell_dict, s);
            let n = prototype_nib(b, c, where_, res)?;
            b.push(cell_dict, n);
        }
        b.add_ref(o, "UICollectionViewCellNibDict", cell_dict);
        if let (Some(h), Some(k)) = (header, hkey) {
            let d = b.array("NSMutableDictionary", &[]);
            let s = b.string(&k);
            b.push(d, s);
            let n = prototype_nib(b, h, where_, res)?;
            b.push(d, n);
            b.add_ref(o, "UICollectionViewSupplementaryViewNibDict", d);
        }
    }
    if let Some(p) = el.get("prefetchingEnabled").filter(|p| *p != "NO") {
        refuse!("<collectionView> prefetchingEnabled={} unsupported ({where_})", repr_str(p));
    }
    b.add_bool(o, "UICollectionViewPrefetchingEnabled", el.get("prefetchingEnabled") == Some("NO"));
    if el.find("viewLayoutGuide").is_some() {
        st.scroll_guides.push(el);
    }
    st.owners.push((el, o));
    Ok(o)
}

// ---------------------------------------------------------------- prototype cells

/// A collectionViewCell / collectionReusableView prototype compiled into an embedded NIBArchive
fn prototype_nib(b: &mut B, el: &El, where_: &str, res: &Res) -> R<usize> {
    let data = prototype_archive(&b.ctx, el, where_, res)?;
    let o = b.new_obj("UINib");
    b.add_bool(o, "captureEnclosingNIBBundleOnDecode", false);
    let d = b.new_obj("NSData");
    b.add(d, "NS.bytes", Val::Data(data));
    b.add_ref(o, "archiveData", d);
    Ok(o)
}

/// The view keys of a prototype swapper from UIDeepDrawRect to UIClipsToBounds, then its background color, set into
/// the slot the shell left
fn prototype_view_keys(b: &mut B, cell: usize, el: &El, where_: &str, res: &Res) -> R<()> {
    b.add_bool(cell, "UIDeepDrawRect", false);
    bool_key(b, cell, el, "multipleTouchEnabled", "UIMultipleTouchEnabled");
    b.add_bool(cell, "UIAutoresizeSubviews", false);
    b.add_i8(cell, "UIAutoresizingMask", autoresizing_mask(el, where_, 36)?);
    if let Some(cm) = el.get("contentMode").filter(|c| *c != "scaleToFill") {
        b.add_i8(cell, "UIContentMode", content_mode_or_crash(cm)?);
    }
    b.add_bool(cell, "UIClipsToBounds", el.get("clipsSubviews") != Some("YES"));
    if let Some(bg) = el.find("color[@key='backgroundColor']") {
        let c = color_el(b, Some(bg), where_, Some(res))?;
        b.set(cell, "UIBackgroundColor", Val::Ref(c));
    }
    Ok(())
}

/// A prototype view's own constraints and its layout guide array: (constraints, whether it has a guide)
fn prototype_constraints(b: &mut B, view_el: &El, view: usize, id_map: &mut Ids, where_: &str, rel_int: Option<bool>) -> R<(Vec<usize>, bool)> {
    let gid = view_el.find("viewLayoutGuide");
    let mut guides: (Guides, Option<usize>) = (gid.map(|g| vec![(g.get("id").map(String::from), view)]).unwrap_or_default(), None);
    let mut own = vec![];
    if view_el.find("constraints").is_some() {
        let (arr, cons) = constraints_block(b, view_el, view, id_map, where_, Some(&mut guides), rel_int, Some(true))?;
        b.add_ref(view, "UIViewAutolayoutConstraints", arr);
        own = cons;
    }
    if gid.is_some() {
        let garr = b.array("NSMutableArray", &[]);
        let Some(g) = guides.1 else { return crash("list index out of range") };
        b.push(garr, g);
        b.add_ref(view, "UIViewLayoutGuides", garr);
    }
    Ok((own, gid.is_some()))
}

fn prototype_archive(ctx: &Ctx, el: &El, where_: &str, res: &Res) -> R<Vec<u8>> {
    let is_cell = el.tag == "collectionViewCell";
    check_shape(el, where_, None)?;
    let mut b = B::new(ctx);
    b.cell_const = true;
    let root = b.new_obj("NSObject");
    let top = b.new_obj("NSArray");
    let fo = b.proxy("IBFilesOwner");
    let fr = b.proxy("IBFirstResponder");
    let [_, _, w, h] = frame(el)?;
    let (_, [cx, cy]) = bounds_center(el)?;
    if el.get("customClass").is_none_or(str::is_empty) {
        refuse!("<{}> requires customClass ({where_})", el.tag);
    }
    // the shell: UIBackgroundColor sits right after UISubviews, its color is made later
    let cell = b.new_obj("UIClassSwapper");
    b.add_geom(cell, "UIBounds", &[0.0, 0.0, w, h]);
    b.add_geom(cell, "UICenter", &[cx, cy]);
    let subs = b.array("NSMutableArray", &[]);
    b.add_ref(cell, "UISubviews", subs);
    if el.find("color[@key='backgroundColor']").is_some() {
        b.add_nil(cell, "UIBackgroundColor");
    }
    let mut id_map: Ids = HashMap::new();
    id_map.insert(el.get("id").unwrap_or(NONE_KEY).into(), cell);
    let mut st = State::default();
    let mut decode = vec![D::O(fo), D::O(fr)];
    let res: &Res = res;
    // SAFETY of lifetimes: the prototype's builder lives only in this function
    let el: &El = el;
    if is_cell {
        let Some(content) = el.find("collectionViewCellContentView[@key='contentView']") else { refuse!("<collectionViewCell> has no contentView ({where_})") };
        check_shape(content, where_, None)?;
        let cv = b.new_obj("UIView");
        set_id(&mut id_map, content, cv);
        add_frame(&mut b, cv, content)?;
        let cvsubs = b.array("NSMutableArray", &[]);
        b.add_ref(cv, "UISubviews", cvsubs);
        let (ckids, cgroups) = build_kids(&mut b, content, where_, res, &mut id_map, &mut st)?;
        ckids.iter().for_each(|k| b.push(cvsubs, *k));
        b.add_bool(cv, "UIDeepDrawRect", false);
        bool_key(&mut b, cv, content, "multipleTouchEnabled", "UIMultipleTouchEnabled");
        b.add_bool(cv, "UIAutoresizeSubviews", false);
        let m = autoresizing_mask(content, where_, 0)?;
        if m != 0 {
            b.add_i8(cv, "UIAutoresizingMask", m);
        }
        if let Some(cm) = content.get("contentMode").filter(|c| *c != "scaleToFill") {
            b.add_i8(cv, "UIContentMode", content_mode_or_crash(cm)?);
        }
        b.add_bool(cv, "UIClipsToBounds", content.get("clipsSubviews") != Some("YES"));
        b.add_bool(cv, "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints", content.get("translatesAutoresizingMaskIntoConstraints") == Some("YES"));
        let (own, has_guide) = prototype_constraints(&mut b, content, cv, &mut id_map, where_, Some(true))?;
        if content.has("insetsLayoutMarginsFromSafeArea") {
            b.add_i8(cv, "UIViewInsetsLayoutMarginsFromSafeArea", 0);
        }
        view_tail(&mut b, cv);
        prototype_view_keys(&mut b, cell, el, where_, res)?;
        // the four system constraints that pin the content view to the cell
        let sysarr = b.array("NSMutableArray", &[]);
        b.add_ref(cell, "UIViewAutolayoutConstraints", sysarr);
        let mut ident = None;
        for a in ["leading", "trailing", "top", "bottom"] {
            let n = super::xib::num(ATTRIBUTES, a).unwrap();
            let c = b.new_obj("NSLayoutConstraint");
            b.add_ref(c, "NSFirstItem", cell);
            b.add_i8(c, "NSFirstAttributeV2", n);
            b.add_i8(c, "NSFirstAttribute", n);
            b.add_ref(c, "NSSecondItem", cv);
            b.add_i8(c, "NSSecondAttributeV2", n);
            b.add_i8(c, "NSSecondAttribute", n);
            b.add_bool(c, "NSShouldBeArchived", false);
            let s = *ident.get_or_insert_with(|| b.string("UIIBSystemGenerated"));
            b.add_ref(c, "NSLayoutIdentifier", s);
            b.push(sysarr, c);
        }
        view_tail(&mut b, cell);
        b.add_str(cell, "UIReuseIdentifier", attr(el, "reuseIdentifier", where_)?);
        b.add_nil(cell, "UISystemBackgroundView");
        b.add_nil(cell, "UIContentConfigurationView");
        b.add_ref(cell, "UIContentView", cv);
        b.add_str(cell, "UIClassName", &swift_class(&b.ctx, el).unwrap());
        b.add_str(cell, "UIOriginalClassName", "UICollectionViewCell");
        b.push(subs, cv);
        decode.extend([D::O(cell), D::O(cv)]);
        if has_guide {
            decode.push(D::Ph);
        }
        decode.extend(own.into_iter().chain(ckids).chain(cgroups.concat()).map(D::O));
    } else {
        let (kids, groups) = build_kids(&mut b, el, where_, res, &mut id_map, &mut st)?;
        kids.iter().for_each(|k| b.push(subs, *k));
        prototype_view_keys(&mut b, cell, el, where_, res)?;
        let (own, has_guide) = prototype_constraints(&mut b, el, cell, &mut id_map, where_, None)?;
        view_tail(&mut b, cell);
        b.add_str(cell, "UIReuseIdentifier", attr(el, "reuseIdentifier", where_)?);
        b.add_str(cell, "UIClassName", &swift_class(&b.ctx, el).unwrap());
        b.add_str(cell, "UIOriginalClassName", "UICollectionReusableView");
        decode.push(D::O(cell));
        if has_guide {
            decode.push(D::Ph);
        }
        decode.extend(own.into_iter().chain(kids).chain(groups.concat()).map(D::O));
    }
    let objarr = b.new_obj("NSArray");
    fill_decode(&mut b, objarr, &decode);
    // connections: outlets from the swapper, then control events under it sorted by selector
    let conn_arr = b.array("NSArray", &[]);
    if let Some(conns) = el.find("connections") {
        for oc in conns.findall("outlet") {
            let prop = attr(oc, "property", where_)?;
            let Some(&dst) = id_map.get(oc.get("destination").unwrap_or(NONE_KEY)) else { refuse!("unroutable outlet {} ({where_})", repr_dict(&oc.attrs)) };
            let c = outlet(&mut b, prop, cell, dst);
            b.push(conn_arr, c);
        }
    }
    let mut events = vec![];
    for node in el.iter_tag("action") {
        let sel = attr(node, "selector", where_)?;
        let Some(&dst) = id_map.get(node.get("destination").unwrap_or(NONE_KEY)) else { refuse!("unroutable action {} ({where_})", repr_str(sel)) };
        let et = node.get("eventType").unwrap_or("touchUpInside");
        let Some(mask) = get(&EVENT_MASKS, et) else { refuse!("eventType {} unsupported ({where_})", repr_str(et)) };
        events.push((format!("{sel}\0{mask:020}"), (sel, mask, dst)));
    }
    for (_, (sel, mask, dst)) in super::sort_pairs(&events, |a, b| a.2 == b.2)? {
        let c = b.new_obj("UIRuntimeEventConnection");
        b.add_str(c, "UILabel", sel);
        // the element whose <connections> carries this action (the last in document order), else the prototype
        let mut src = el.get("id");
        for n in el.iter().into_iter().skip(1) {
            if n.find("connections").is_some_and(|c| c.findall("action").iter().any(|a| a.get("selector") == Some(sel))) {
                src = n.get("id");
            }
        }
        let Some(&s) = id_map.get(src.unwrap_or(NONE_KEY)) else { return crash(format!("KeyError: {}", repr_opt(src))) };
        b.add_ref(c, "UISource", s);
        b.add_ref(c, "UIDestination", dst);
        b.add_int_fit(c, "UIEventMask", mask);
        b.push(conn_arr, c);
    }
    let empty = b.empty_array();
    b.fill(top, &[fo, fr, cell]);
    b.add_ref(root, "UINibTopLevelObjectsKey", top);
    b.add_ref(root, "UINibObjectsKey", objarr);
    b.add_ref(root, "UINibConnectionsKey", conn_arr);
    b.root_tail(root, empty, None);
    b.finalize()
}

// ---------------------------------------------------------------- scene view nibs

/// Walks `root` in document order without descending into prototype cell/reusable-view subtrees
/// (prototypes compile into their own embedded archives).
fn non_prototype_nodes<'e>(root: &'e El) -> Vec<&'e El> {
    fn go<'e>(el: &'e El, out: &mut Vec<&'e El>) {
        if matches!(el.tag.as_str(), "collectionViewCell" | "collectionReusableView" | "tableViewCell") {
            return;
        }
        out.push(el);
        for k in &el.kids {
            go(k, out);
        }
    }
    let mut out = vec![];
    go(root, &mut out);
    out
}

/// True when the view nib needs the Upstream placeholder: an outlet or action crossing between the controller and its
/// view tree (constraint outlets included), excluding prototype cell subtrees
fn has_upstream(vc: &El) -> bool {
    let Some(view) = vc.find("*[@key='view']") else { return false };
    let nodes = non_prototype_nodes(view);
    let inside: Vec<&str> = nodes.iter().filter_map(|e| id(e)).collect();
    let vid = vc.get("id");
    if view.findall("connections/outlet").iter().any(|o| o.get("destination") == vid)
        || nodes.iter().any(|n| n.find("connections").is_some_and(|c| c.findall("action").iter().any(|a| a.get("destination") == vid)))
    {
        return true;
    }
    vc.find("connections").is_some_and(|c| c.findall("outlet").iter().any(|o| o.get("destination").is_some_and(|d| inside.contains(&d))))
}

/// <vcId>-view-<viewId>.nib: [FO, FR, (Upstream), view]
fn scene_view_nib(ctx: &Ctx, vc: &El, root_el: &El, where_: &str, res: &Res, device: Option<(f64, f64)>, fr_id: Option<&str>) -> R<Vec<u8>> {
    let mut b = B::new(ctx);
    let root = b.new_obj("NSObject");
    let top = b.new_obj("NSArray");
    let fo = b.proxy("IBFilesOwner");
    let fr = b.proxy("IBFirstResponder");
    let vc_id = vc.get("id");
    let up = has_upstream(vc).then(|| b.proxy("UpstreamPlaceholder-1"));
    let mut st = State::default();
    let mut ids: Ids = HashMap::new();
    // <layoutGuides> become legacy top/bottom guides on the root view
    if let Some(g) = vc.find("layoutGuides") {
        if root_el.tag != "view" {
            refuse!("<layoutGuides> on a <{}> scene not supported ({where_})", root_el.tag);
        }
        let mut other: Vec<&str> = g.kids.iter().map(|k| k.tag.as_str()).filter(|t| *t != "viewControllerLayoutGuide").collect();
        if !other.is_empty() {
            other.sort();
            other.dedup();
            refuse!("<layoutGuides> has unsupported {} ({where_})", repr_list(&other));
        }
        st.legacy_root = Some(root_el);
        st.legacy_guides = g.kids.iter().collect();
    }
    let (view, groups) = scene_element(&mut b, root_el, where_, res, &mut ids, &mut st)?;
    // a frameless scene view below iOS 17 takes the default device's size
    let mut device = device;
    if device.is_none() && FRAMELESS_TAGS.contains(&root_el.tag.as_str()) && root_el.find("rect[@key='frame']").is_none() && b.ctx.min_deploy.is_some_and(|d| d < (17, 0)) {
        device = Some(PRE_17_SIZE);
    }
    if let (Some((w, h)), None) = (device, vc.find("freeformSimulatedSizeMetrics")) {
        b.set(view, "UIBounds", super::geom(&[0.0, 0.0, w, h]));
        b.set(view, "UICenter", super::geom(&[w / 2.0, h / 2.0]));
    }
    let mut tops = vec![fo, fr];
    tops.extend(up);
    tops.push(view);
    b.fill(top, &tops);
    // decode order: view, root guide placeholders, root constraints, subviews, subview scroll placeholders, subview
    // constraint groups, visual-effect content views
    let mut decode: Vec<D> = tops.iter().map(|o| D::O(*o)).collect();
    decode.extend(st.extras.iter().filter(|(e, _)| std::ptr::eq(*e, root_el)).map(|(_, x)| D::O(*x)));
    decode.extend(root_el.findall("viewLayoutGuide").iter().map(|_| D::Ph));
    decode.extend(groups.concat().into_iter().map(D::O));
    decode.extend(st.legacy_guide_objs.iter().map(|o| D::O(*o)));
    decode.extend(st.kid_decode.iter().map(|(k, _)| D::O(*k)));
    decode.extend(st.extras.iter().filter(|(e, _)| !std::ptr::eq(*e, root_el)).map(|(_, x)| D::O(*x)));
    for e in st.scroll_guides.iter().filter(|e| !std::ptr::eq(**e, root_el)) {
        decode.extend(e.findall("viewLayoutGuide").iter().map(|_| D::Ph));
    }
    for (_, g) in &st.kid_decode {
        decode.extend(g.concat().into_iter().map(D::O));
    }
    decode.extend(st.vev.iter().map(|o| D::O(*o)));
    let objarr = b.new_obj("NSArray");
    fill_decode(&mut b, objarr, &decode);
    // outlets: the controller's own, then those inside the view tree (the owner as source, Upstream as destination)
    let mut conns: Vec<(Option<String>, usize, usize)> = vec![];
    let mut known: Vec<(Option<&str>, usize)> = vec![(root_el.get("id"), view)];
    for (k, v) in &ids {
        known.retain(|(kk, _)| *kk != Some(k.as_str()));
        known.push((Some(k.as_str()), *v));
    }
    for oc in vc.find("connections").map(|c| c.findall("outlet")).unwrap_or_default() {
        if let Some(&(_, dst)) = known.iter().rev().find(|(k, _)| *k == oc.get("destination")) {
            let Some(up) = up else { refuse!("outlet {} needs an upstream placeholder ({where_})", repr_opt(oc.get("property"))) };
            conns.push((oc.get("property").map(String::from), up, dst));
        }
    }
    let mut owner: Vec<(&El, usize)> = vec![(root_el, view)];
    owner.extend(st.owners.iter().copied());
    let mut actions: Vec<(Option<String>, usize, usize, Option<i64>)> = vec![];
    for node in non_prototype_nodes(root_el) {
        let Some(rc) = node.find("connections") else { continue };
        for oc in rc.findall("outlet") {
            if oc.get("destination") != vc_id {
                refuse!("unroutable outlet {} ({where_})", repr_dict(&oc.attrs));
            }
            let src = owner
                .iter()
                .rev()
                .find(|(e, _)| std::ptr::eq(*e, node))
                .map(|(_, o)| *o)
                .or_else(|| node.get("id").and_then(|nid| known.iter().rev().find(|(k, _)| *k == Some(nid)).map(|(_, o)| *o)));
            let (Some(up), Some(src)) = (up, src) else { refuse!("outlet {} unroutable ({where_})", repr_opt(oc.get("property"))) };
            conns.push((Some(attr(oc, "property", where_)?.into()), src, up));
        }
        for ac in rc.findall("action") {
            let src = owner
                .iter()
                .rev()
                .find(|(e, _)| std::ptr::eq(*e, node))
                .map(|(_, o)| *o)
                .or_else(|| node.get("id").and_then(|nid| known.iter().rev().find(|(k, _)| *k == Some(nid)).map(|(_, o)| *o)));
            let Some(src) = src else { refuse!("action {} source unroutable ({where_})", repr_opt(ac.get("selector"))) };
            let dst_id = ac.get("destination");
            let dst = if dst_id == vc_id {
                up
            } else if fr_id.is_some() && dst_id == fr_id {
                Some(fr)
            } else {
                known.iter().rev().find(|(k, _)| *k == dst_id).map(|(_, o)| *o)
            };
            let Some(dst) = dst else { refuse!("action {} destination {} unroutable ({where_})", repr_opt(ac.get("selector")), repr_opt(dst_id)) };
            let mask = match ac.get("eventType") {
                None => None,
                Some(ev) => match get(&EVENT_MASKS, ev) {
                    Some(m) => Some(m),
                    None => refuse!("action eventType {} not supported ({where_})", repr_str(ev)),
                },
            };
            actions.push((ac.get("selector").map(String::from), src, dst, mask));
        }
    }
    let conn_arr = b.array("NSArray", &[]);
    if conns.len() > 1 && conns.iter().any(|c| c.0.is_none()) {
        return crash("'<' not supported between instances of 'NoneType' and 'str'");
    }
    conns.sort_by(|a, b| a.0.cmp(&b.0));
    for (prop, src, dst) in &conns {
        let c = outlet(&mut b, label_of(prop)?, *src, *dst);
        b.push(conn_arr, c);
    }
    let c = outlet(&mut b, "view", fo, view);
    b.push(conn_arr, c);
    if !actions.is_empty() {
        for (sel, src, dst, mask) in super::sort_by_opt(&actions, |a| a.0.clone())? {
            let Some(sel) = sel else { return crash("'NoneType' object has no attribute 'encode'") };
            let e = b.new_obj("UIRuntimeEventConnection");
            b.add_str(e, "UILabel", &sel);
            b.add_ref(e, "UISource", src);
            b.add_ref(e, "UIDestination", dst);
            if let Some(m) = mask {
                b.add_int_fit(e, "UIEventMask", m);
            }
            b.push(conn_arr, e);
        }
    }
    let empty = b.empty_array();
    b.add_ref(root, "UINibTopLevelObjectsKey", top);
    b.add_ref(root, "UINibObjectsKey", objarr);
    b.add_ref(root, "UINibConnectionsKey", conn_arr);
    // flow layouts' estimatedItemSize key-value pairs
    let flows: Vec<usize> = b.pairs.iter().filter(|(e, _)| e.is_none()).map(|(_, t)| *t).collect();
    let kv = if flows.is_empty() {
        None
    } else {
        let kvp = b.array("NSArray", &[]);
        for t in flows {
            let p = b.new_obj("UINibKeyValuePair");
            let v = b.new_obj("NSValue");
            b.add_i8(v, "NS.special", 2);
            b.add_str(v, "NS.sizeval", ESTIMATED_ITEM_SIZE);
            b.add_ref(p, "UIObject", t);
            b.add_ref(p, "UIValue", v);
            b.add_str(p, "UIKeyPath", "estimatedItemSize");
            b.push(kvp, p);
        }
        Some(kvp)
    };
    b.root_tail(root, empty, kv);
    b.finalize()
}

// ---------------------------------------------------------------- view controller nibs

const LARGE_TITLE_MODES: [(&str, i64); 2] = [("automatic", 0), ("never", 2)];

/// <barButtonItem>: title / image items and system items (done: UIStyle 2 for style="done", else 1)
fn bar_button_item(b: &mut B, el: &El, where_: &str) -> R<usize> {
    let o = b.new_obj("UIBarButtonItem");
    if el.get("enabled") != Some("NO") {
        b.add_bool(o, "UIEnabled", false);
    }
    if let Some(sys) = el.get("systemItem") {
        let n = get(&[("done", 0), ("flexibleSpace", 5)], sys);
        if n.is_none() || !el.unknown_attrs(&["key", "style", "systemItem", "id"]).is_empty() || (sys == "flexibleSpace") != (el.get("style") == Some("plain")) {
            refuse!("<barButtonItem> systemItem={} unsupported ({where_})", repr_str(sys));
        }
        b.add_bool(o, "UIIsSystemItem", false);
        b.add_i8(o, "UISystemItem", n.unwrap());
        if sys == "flexibleSpace" {
            b.add_bool(o, "UIHidesSharedBG", false);
        } else {
            b.add_i8(o, "UIStyle", if el.get("style") == Some("done") { 2 } else { 1 });
        }
        return Ok(o);
    }
    if let Some(s) = el.get("style").filter(|s| *s != "plain") {
        refuse!("<barButtonItem> style={} unsupported ({where_})", repr_str(s));
    }
    b.add_i8(o, "UIStyle", 1);
    if let Some(t) = el.get("title") {
        let s = localizable(b, t, el.get("id").filter(|i| !i.is_empty()).map(|i| format!("{i}.title")));
        b.add_ref(o, "UITitle", s);
    }
    if let Some(name) = el.get("image") {
        let img = b.image_nib(name, el.get("catalog") == Some("system"));
        b.add_ref(o, "UIImage", img);
    }
    Ok(o)
}

fn has_uda(el: &El) -> bool {
    el.find("userDefinedRuntimeAttributes").is_some()
}

type Items<'a> = Vec<(&'a El, usize)>;

/// <navigationItem>: title (+ attributed mirror), left / right items, shared empty center groups, large-title mode.
/// Returns (item, [(element, bar item)]) with the left item first.
fn nav_item<'a>(b: &mut B, el: &'a El, where_: &str) -> R<(usize, Items<'a>)> {
    if !el.unknown_attrs(&["key", "title", "id", "largeTitleDisplayMode"]).is_empty() {
        refuse!("<navigationItem> attributes {} not supported ({where_})", repr_dict(&el.attrs));
    }
    let o = b.new_obj("UINavigationItem");
    if let Some(title) = el.get("title") {
        let t = localizable(b, title, Some(format!("{}.title", none(el.get("id")))));
        b.add_ref(o, "UITitle", t);
        let at = b.new_obj("NSAttributedString");
        b.add_ref(at, "NSString", t);
        let attrs = b.array("NSDictionary", &[]);
        b.add_ref(at, "NSAttributes", attrs);
        b.add_ref(o, "UIAttributedTitle", at);
    }
    let left_el = el.find("barButtonItem[@key='leftBarButtonItem']");
    let left = match left_el {
        Some(l) => Some(bar_button_item(b, l, where_)?),
        None => None,
    };
    if left.is_some() && left_el.is_some_and(has_uda) {
        refuse!("leftBarButtonItem runtime attributes unsupported ({where_})");
    }
    if let Some(l) = left {
        b.add_ref(o, "UILeftBarButtonItem", l);
    }
    let mut right_els = el.find("rightBarButtonItems").map(|r| r.findall("barButtonItem")).unwrap_or_default();
    if let Some(single) = el.find("barButtonItem[@key='rightBarButtonItem']") {
        right_els = vec![single];
    }
    let mut right_objs = vec![];
    if let Some(first) = right_els.first() {
        let f = bar_button_item(b, first, where_)?;
        right_objs.push(f);
        b.add_ref(o, "UIRightBarButtonItem", f);
    }
    if let Some(l) = left {
        let arr = b.array("NSArray", &[l]);
        b.add_ref(o, "UILeftBarButtonItems", arr);
    }
    let e = b.empty_array();
    b.add_ref(o, "UICenterItemGroups", e);
    if !right_els.is_empty() {
        let arr = b.array("NSArray", &[right_objs[0]]);
        for item in &right_els[1..] {
            let r = bar_button_item(b, item, where_)?;
            right_objs.push(r);
            b.push(arr, r);
        }
        b.add_ref(o, "UIRightBarButtonItems", arr);
    }
    let mode = match el.get("largeTitleDisplayMode") {
        Some(m) => match get(&LARGE_TITLE_MODES, m) {
            Some(n) => n,
            None => refuse!("<navigationItem> largeTitleDisplayMode={} unsupported ({where_})", repr_str(m)),
        },
        None => 0,
    };
    b.add_i8(o, "UILargeTitleDisplayMode", mode);
    let mut items: Items = left_el.into_iter().zip(left).collect();
    items.extend(right_els.into_iter().zip(right_objs));
    Ok((o, items))
}

fn view_nib_name(vc: &El) -> R<String> {
    match (vc.find("*[@key='view']").and_then(id), id(vc)) {
        (Some(v), Some(c)) => Ok(format!("{c}-view-{v}")),
        _ => refuse!("scene view controller has no keyed view ({})", none(vc.get("id"))),
    }
}

/// What a controller swapper made, for the decode list and the connections
struct Made<'a> {
    vc: &'a El,
    swapper: usize,
    ph: usize,
    toolbar: Items<'a>,
    nav_items: Items<'a>,
    nav_obj: Option<usize>,
    sort: String,
    name: String,
}

impl<'a> Made<'a> {
    fn items(&self) -> impl Iterator<Item = &(&'a El, usize)> {
        self.toolbar.iter().chain(&self.nav_items)
    }
}

/// The controller swapper's values, shared by standalone scene nibs and split children
fn vc_swapper<'a>(b: &mut B, swapper: usize, vc: &'a El, where_: &str, parent: Option<usize>) -> R<Made<'a>> {
    let sort = view_nib_name(vc)?;
    let mut made = Made { vc, swapper, ph: 0, toolbar: vec![], nav_items: vec![], nav_obj: None, sort: sort.clone(), name: String::new() };
    if let Some(t) = vc.get("title") {
        let s = localizable(b, t, Some(format!("{}.title", none(vc.get("id")))));
        b.add_ref(swapper, "UITitle", s);
    }
    if let Some(nav) = vc.find("navigationItem[@key='navigationItem']") {
        let (n, items) = nav_item(b, nav, where_)?;
        made.nav_obj = Some(n);
        made.nav_items = items;
        b.add_ref(swapper, "UINavigationItem", n);
    }
    let ext = b.array("NSDictionary", &[]);
    if has_upstream(vc) {
        let s = b.string("UpstreamPlaceholder-1");
        b.push(ext, s);
        b.push(ext, swapper);
    }
    b.add_ref(swapper, "UIExternalObjectsTableForViewLoading", ext);
    let ident = vc.get("storyboardIdentifier").filter(|i| !i.is_empty());
    made.name = ident.map_or_else(|| format!("UIViewController-{}", none(vc.get("id"))), String::from);
    b.add_str(swapper, "UINibName", &sort);
    if let Some(i) = ident {
        let s = b.string(i);
        b.add_ref(swapper, "UIStoryboardIdentifier", s);
        if vc.get("useStoryboardIdentifierAsRestorationIdentifier") == Some("YES") {
            b.add_ref(swapper, "UIRestorationIdentifier", s);
        }
    }
    if let Some(p) = parent {
        b.add_ref(swapper, "UIParentViewController", p);
    }
    if vc.find("toolbarItems").is_some() {
        let arr = b.array("NSArray", &[]);
        for item in vc.find("toolbarItems").unwrap().findall("barButtonItem") {
            let o = bar_button_item(b, item, where_)?;
            made.toolbar.push((item, o));
            b.push(arr, o);
        }
        b.add_ref(swapper, "UIToolbarItems", arr);
    }
    if let Some(v) = vc.get("extendedLayoutIncludesOpaqueBars") {
        if v != "YES" {
            refuse!("extendedLayoutIncludesOpaqueBars unsupported ({where_})");
        }
        b.add_i8(swapper, "UIKeyExtendedLayoutIncludesOpaqueBars", 1);
    }
    if let Some(v) = vc.get("clearsSelectionOnViewWillAppear") {
        if v != "NO" {
            refuse!("clearsSelectionOnViewWillAppear unsupported ({where_})");
        }
        b.add_bool(swapper, "UIClearsSelectionOnViewWillAppear", true);
    }
    let Some(orig) = get(&VC_ORIGINAL_CLASS, &vc.tag) else { return crash(format!("KeyError: {}", repr_str(&vc.tag))) };
    b.add_str(swapper, "UIClassName", &swift_class(&b.ctx, vc).unwrap_or(orig.into()));
    b.add_str(swapper, "UIOriginalClassName", orig);
    Ok(made)
}

/// The bar-item elements carrying runtime attributes, in the verified emit order. Split nibs: toolbar groups, then
/// navigation groups, children in reverse; within a group document order. Standalone scene nibs: document order,
/// except the last toolbar attribute item rotates to the front when the toolbar holds >= 5 of them or a flexible space
/// precedes the last one.
fn kvp_item_order<'a>(vc: Option<&'a El>, split_children: &[&'a El]) -> Vec<&'a El> {
    fn items_of(vc: &El) -> (Vec<&El>, Vec<&El>, Vec<&El>) {
        let raw = vc.find("toolbarItems").map(|t| t.findall("barButtonItem")).unwrap_or_default();
        let tool = raw.iter().copied().filter(|i| has_uda(i)).collect();
        let mut navs = vec![];
        if let Some(nav) = vc.find("navigationItem[@key='navigationItem']") {
            navs.extend(nav.find("rightBarButtonItems").map(|r| r.findall("barButtonItem")).unwrap_or_default().into_iter().filter(|i| has_uda(i)));
            navs.extend(nav.find("barButtonItem[@key='rightBarButtonItem']").filter(|s| has_uda(s)));
        }
        (raw, tool, navs)
    }
    let Some(vc) = vc else {
        let mut out = vec![];
        for kind in [1, 2] {
            for c in split_children.iter().rev() {
                let (_, t, n) = items_of(c);
                out.extend(if kind == 1 { t } else { n });
            }
        }
        return out;
    };
    let (raw, tool, navs) = items_of(vc);
    let Some(last) = tool.last() else { return navs };
    let li = raw.iter().position(|e| std::ptr::eq(*e, *last)).unwrap();
    if tool.len() >= 5 || raw[..li].iter().any(|i| i.has("systemItem")) {
        let mut out = vec![*last];
        out.extend(navs);
        out.extend(&tool[..tool.len() - 1]);
        return out;
    }
    let mut out = tool;
    out.extend(navs);
    out
}

/// The UINibKeyValuePairs array for bar-item runtime attributes (booleans share one NSNumber: true), or None
fn emit_pairs(b: &mut B, ordered: Vec<&El>, items: &[(&El, usize)]) -> R<Option<usize>> {
    let mut pairs = vec![];
    for el in ordered.into_iter().filter(|e| has_uda(e)) {
        let Some(&(_, t)) = items.iter().rev().find(|(e, _)| id(e).is_some() && e.get("id") == el.get("id")) else { return crash(format!("KeyError: {}", repr_opt(el.get("id")))) };
        pairs.push((el, t));
    }
    if pairs.is_empty() {
        return Ok(None);
    }
    let arr = b.array("NSArray", &[]);
    let mut boolnum = None;
    for (el, target) in pairs {
        for a in el.find("userDefinedRuntimeAttributes").unwrap().findall("userDefinedRuntimeAttribute") {
            let (t, kp) = (a.get("type"), a.get("keyPath"));
            let p = b.new_obj("UINibKeyValuePair");
            let v = match t {
                Some("boolean") => *boolnum.get_or_insert_with(|| {
                    let n = b.new_obj("NSNumber");
                    b.add_i8(n, "NS.intval", 1);
                    n
                }),
                Some("string") => b.string(attr(a, "value", &format!("runtime attribute {}", repr_opt(kp)))?),
                _ => refuse!("unsupported runtime attribute type {} ({})", repr_opt(t), none(kp)),
            };
            b.add_ref(p, "UIObject", target);
            b.add_ref(p, "UIValue", v);
            let Some(kp) = kp else { return crash("'NoneType' object has no attribute 'encode'") };
            b.add_str(p, "UIKeyPath", kp);
            b.push(arr, p);
        }
    }
    Ok(Some(arr))
}

/// Outlet labels of controller connections to bar items, sorted, then sceneViewController
fn outlet_conns(b: &mut B, conn_arr: usize, outlets: &[(Option<String>, usize, usize)], fo: usize, scene: usize) -> R<()> {
    let mut labels = sorted_labels(outlets.iter().map(|o| o.0.clone()).collect())?;
    labels.push(Some("sceneViewController".into()));
    for label in labels {
        let l = label_of(&label)?;
        let (src, dst) = if l == "sceneViewController" { (fo, scene) } else { outlets.iter().find(|o| o.0 == label).map(|o| (o.1, o.2)).unwrap() };
        let c = outlet(b, l, src, dst);
        b.push(conn_arr, c);
    }
    Ok(())
}

/// A controller's outlets to its bar items (others target the view nib)
fn bar_outlets(made: &Made, targets: &[(&El, usize)]) -> Vec<(Option<String>, usize, usize)> {
    let mut out = vec![];
    for oc in made.vc.find("connections").map(|c| c.findall("outlet")).unwrap_or_default() {
        let dst = targets.iter().rev().find(|(e, _)| id(e).is_some() && e.get("id") == oc.get("destination")).map(|(_, o)| *o);
        if let Some(d) = dst {
            out.push((oc.get("property").map(String::from), made.swapper, d));
        }
    }
    out
}

/// Bar-item action events: (selector, source, destination)
fn bar_events(made: &Made, where_: &str) -> R<Vec<(String, (usize, usize))>> {
    let mut out = vec![];
    for (el, obj) in made.items() {
        for ac in el.find("connections").map(|c| c.findall("action")).unwrap_or_default() {
            if ac.get("destination") != made.vc.get("id") {
                refuse!("action destination outside scene ({where_})");
            }
            out.push((attr(ac, "selector", where_)?.to_string(), (*obj, made.swapper)));
        }
    }
    Ok(out)
}

fn emit_events(b: &mut B, conn_arr: usize, events: &[(String, (usize, usize))]) -> R<()> {
    for (sel, (src, dst)) in super::sort_pairs(events, |a, b| a == b)? {
        let c = b.new_obj("UIRuntimeEventConnection");
        b.add_str(c, "UILabel", &sel);
        b.add_ref(c, "UISource", src);
        b.add_ref(c, "UIDestination", dst);
        b.push(conn_arr, c);
    }
    Ok(())
}

/// A scene's controller nib: (bytes, name)
fn scene_vc_nib(ctx: &Ctx, vc: &El, where_: &str) -> R<(Vec<u8>, String)> {
    let mut b = B::new(ctx);
    let root = b.new_obj("NSObject");
    let top = b.new_obj("NSArray");
    let fo = b.proxy("IBFilesOwner");
    let fr = b.proxy("IBFirstResponder");
    let sbph = b.proxy("UIStoryboardPlaceholder");
    let swapper = b.new_obj("UIClassSwapper");
    let made = vc_swapper(&mut b, swapper, vc, where_, None)?;
    b.fill(top, &[fo, fr, sbph, swapper]);
    let mut decode = vec![fo, fr, sbph, swapper];
    decode.extend(made.nav_obj);
    decode.extend(made.items().map(|(_, o)| *o));
    let objarr = b.array("NSArray", &decode);
    // connections: storyboard first, then bar-item outlets with sceneViewController last, then events
    let conn_arr = b.array("NSArray", &[]);
    let c1 = outlet(&mut b, "storyboard", swapper, sbph);
    b.push(conn_arr, c1);
    let items: Vec<(&El, usize)> = made.items().copied().collect();
    outlet_conns(&mut b, conn_arr, &bar_outlets(&made, &items), fo, swapper)?;
    emit_events(&mut b, conn_arr, &bar_events(&made, where_)?)?;
    let empty = b.empty_array();
    b.add_ref(root, "UINibTopLevelObjectsKey", top);
    b.add_ref(root, "UINibObjectsKey", objarr);
    b.add_ref(root, "UINibConnectionsKey", conn_arr);
    let kv = emit_pairs(&mut b, kvp_item_order(Some(vc), &[]), &items)?;
    b.root_tail(root, empty, kv);
    Ok((b.finalize()?, made.name))
}

/// A splitViewController scene: one nib with the split swapper and every child controller swapper. Children arrive in
/// relationship order (master, supplementary, detail).
fn scene_split_nib(ctx: &Ctx, split: &El, children: &[&El], where_: &str) -> R<(Vec<u8>, String)> {
    let mut b = B::new(ctx);
    let root = b.new_obj("NSObject");
    let top = b.new_obj("NSArray");
    // placeholders: children reachable by segue first, then the rest
    let mut top_children: Vec<&El> = vec![];
    for s in split.findall("./connections/segue").into_iter().rev() {
        if let Some(c) = children.iter().rev().find(|c| c.get("id") == s.get("destination")) {
            top_children.push(c);
        }
    }
    for c in children {
        if !top_children.iter().any(|t| std::ptr::eq(*t, *c)) {
            top_children.push(c);
        }
    }
    let mut ph_by_id: Vec<(Option<&str>, usize)> = vec![];
    for c in &top_children {
        let p = b.proxy("UIStoryboardPlaceholder");
        ph_by_id.retain(|(k, _)| *k != c.get("id"));
        ph_by_id.push((c.get("id"), p));
    }
    let ph = |c: &El| ph_by_id.iter().find(|(k, _)| *k == c.get("id")).unwrap().1;
    let top_phs: Vec<usize> = top_children.iter().map(|c| ph(c)).collect();
    let child_phs: Vec<usize> = children.iter().map(|c| ph(c)).collect();
    let fo = b.proxy("IBFilesOwner");
    let fr = b.proxy("IBFirstResponder");
    let split_ph = b.proxy("UIStoryboardPlaceholder");
    let ident = split.get("storyboardIdentifier").filter(|i| !i.is_empty());
    let name = ident.map_or_else(|| format!("UISplitViewController-{}", none(split.get("id"))), String::from);
    // the split swapper
    let sw = b.new_obj("UIClassSwapper");
    if let Some(i) = ident {
        b.add_str(sw, "UIStoryboardIdentifier", i);
    }
    let child_arr = b.array("NSMutableArray", &[]);
    b.add_ref(sw, "UIChildViewControllers", child_arr);
    if let Some(v) = split.get("extendedLayoutIncludesOpaqueBars") {
        if v != "YES" {
            refuse!("extendedLayoutIncludesOpaqueBars unsupported ({where_})");
        }
        b.add_i8(sw, "UIKeyExtendedLayoutIncludesOpaqueBars", 1);
    }
    if let Some(v) = split.get("allowDoubleColumnStyle") {
        if v != "YES" {
            refuse!("allowDoubleColumnStyle unsupported ({where_})");
        }
        b.add_i8(sw, "UISplitViewControllerStyle", 2);
    }
    b.add_i8(sw, "UISplitViewControllerPrimaryEdge", 0);
    for (a, key, table) in [
        ("primaryBackgroundStyle", "UISplitViewControllerPrimaryBackgroundStyle", &[("sidebar", 1)][..]),
        ("preferredDisplayMode", "UISplitViewControllerPreferredDisplayMode", &[("beside", 2)][..]),
        ("behavior", "UISplitViewControllerPreferredSplitBehavior", &[("tile", 1)][..]),
    ] {
        if let Some(v) = split.get(a) {
            let Some(n) = get(table, v) else { refuse!("{a}={} unsupported ({where_})", repr_str(v)) };
            b.add_i8(sw, key, n);
        }
    }
    let mut made = vec![];
    for (c, p) in children.iter().zip(&child_phs) {
        let s = b.new_obj("UIClassSwapper");
        let mut m = vc_swapper(&mut b, s, c, where_, Some(sw))?;
        m.ph = *p;
        made.push(m);
        b.push(child_arr, s);
    }
    b.add_str(sw, "UIClassName", &swift_class(&b.ctx, split).unwrap_or("UISplitViewController".into()));
    b.add_str(sw, "UIOriginalClassName", "UISplitViewController");
    let mut tops = top_phs;
    tops.extend([fo, fr, split_ph, sw]);
    b.fill(top, &tops);
    // decode: children sorted by storyboard identifier (missing last), each with nav + toolbar items, then right items
    let mut order: Vec<usize> = (0..made.len()).collect();
    order.sort_by_key(|&i| (children[i].get("storyboardIdentifier").is_none(), children[i].get("storyboardIdentifier").unwrap_or("").to_string()));
    let mut decode = tops;
    decode.extend(order.iter().map(|&i| made[i].swapper));
    for &i in &order {
        decode.extend(made[i].nav_obj);
        decode.extend(made[i].toolbar.iter().map(|(_, o)| *o));
    }
    for &i in &order {
        decode.extend(made[i].nav_items.iter().map(|(_, o)| *o));
    }
    let objarr = b.array("NSArray", &decode);
    let conn_arr = b.array("NSArray", &[]);
    let c = outlet(&mut b, "storyboard", sw, split_ph);
    b.push(conn_arr, c);
    // child storyboard connections sort by the child's view-nib name
    let mut by_sort: Vec<&Made> = made.iter().collect();
    by_sort.sort_by(|a, b| a.sort.cmp(&b.sort));
    for m in by_sort {
        let c = outlet(&mut b, "storyboard", m.swapper, m.ph);
        b.push(conn_arr, c);
    }
    let all_items: Vec<(&El, usize)> = made.iter().flat_map(|m| m.items().copied()).collect();
    let outlets: Vec<_> = made.iter().flat_map(|m| bar_outlets(m, &all_items)).collect();
    outlet_conns(&mut b, conn_arr, &outlets, fo, sw)?;
    let mut events = vec![];
    for m in &made {
        events.extend(bar_events(m, where_)?);
    }
    emit_events(&mut b, conn_arr, &events)?;
    let empty = b.empty_array();
    b.add_ref(root, "UINibTopLevelObjectsKey", top);
    b.add_ref(root, "UINibObjectsKey", objarr);
    b.add_ref(root, "UINibConnectionsKey", conn_arr);
    let kv = emit_pairs(&mut b, kvp_item_order(None, children), &all_items)?;
    b.root_tail(root, empty, kv);
    Ok((b.finalize()?, name))
}

/// Child controllers in relationship order (master, supplementary, detail)
fn split_children<'e>(split: &'e El, where_: &str) -> R<Vec<Option<&'e str>>> {
    let Some(conns) = split.find("connections") else { refuse!("<splitViewController> needs relationship segues ({where_})") };
    let mut rel: Vec<(&str, Option<&str>)> = vec![];
    for sg in conns.findall("segue") {
        let r = sg.get("relationship");
        if sg.get("kind") != Some("relationship") || !r.is_some_and(|r| SPLIT_RELATIONSHIPS.contains(&r)) || rel.iter().any(|(k, _)| Some(*k) == r) {
            refuse!("<splitViewController> segue {} unsupported ({where_})", repr_dict(&sg.attrs));
        }
        rel.push((r.unwrap(), sg.get("destination")));
    }
    Ok(SPLIT_RELATIONSHIPS.iter().filter_map(|r| rel.iter().find(|(k, _)| k == r).map(|(_, d)| *d)).collect())
}

// ---------------------------------------------------------------- navigation controllers

#[allow(clippy::too_many_arguments)]
fn nav_bar(b: &mut B, bar: usize, items: usize, hugging: usize, item: usize, nav_sw: usize, rect: &El, insets: bool, where_: &str) -> R<()> {
    // Apple ignores the XML width/height: zero width, 54 pt tall, at the frame's y
    let y = pf(Some(attr(rect, "y", where_)?))?;
    b.add_geom(bar, "UIBounds", &[0.0, 0.0, 0.0, 54.0]);
    b.add_geom(bar, "UICenter", &[0.0, y + 27.0]);
    b.add_bool(bar, "UIDeepDrawRect", false);
    b.add_bool(bar, "UIAutoresizeSubviews", false);
    b.add_i8(bar, "UIAutoresizingMask", 2);
    b.add_ref(bar, "UIViewContentHuggingPriority", hugging);
    b.add_geom(bar, "UIViewLayoutMargins", &[0.0, 0.0, 0.0, 0.0]);
    b.add_bool(bar, "UIViewLayoutMarginsAreDirectional", false);
    if insets {
        b.add_i8(bar, "UIViewInsetsLayoutMarginsFromSafeArea", 0);
    }
    view_tail(b, bar);
    b.add_bool(bar, "UIIsLocked", false);
    b.add_ref(bar, "UIItems", items);
    b.add_ref(bar, "UIDelegate", nav_sw);
    b.add_i8(bar, "UIBarPosition", 2);
    b.add_i8(bar, "UIBarTranslucence", 1);
    b.fill(items, &[item]);
    Ok(())
}

fn sorted_set(names: Vec<&str>) -> Vec<&str> {
    let mut n = names;
    n.sort();
    n.dedup();
    n
}

/// A navigation controller scene with its root controller, as Apple writes MainInterface.storyboard
fn scene_nav_nib(ctx: &Ctx, nav: &El, root: &El, root_view_nib: &str, where_: &str) -> R<(Vec<u8>, String)> {
    if !nav.unknown_attrs(&["automaticallyAdjustsScrollViewInsets", "id", "sceneMemberID"]).is_empty() || nav.get("automaticallyAdjustsScrollViewInsets") != Some("NO") {
        refuse!("<navigationController> attributes {} not supported ({where_})", repr_dict(&nav.attrs));
    }
    let bar_el = nav.find("navigationBar[@key='navigationBar']");
    let Some(bar_el) = bar_el.filter(|b| b.unknown_attrs(&["key", "contentMode", "id"]).is_empty() && b.get("contentMode") == Some("scaleToFill")) else {
        refuse!("<navigationController> needs a plain navigationBar ({where_})")
    };
    let mask = bar_el.find("autoresizingMask[@key='autoresizingMask']");
    let rect = bar_el.find("rect[@key='frame']");
    let (Some(_), Some(rect)) = (mask.filter(|m| m.attr_names() == ["key"]), rect) else { refuse!("<navigationBar> frame/autoresizingMask not supported ({where_})") };
    let extra = nav.kids.iter().any(|c| !["toolbarItems", "navigationBar", "nil", "connections"].contains(&c.tag.as_str()));
    let item_el = root.find("navigationItem[@key='navigationItem']");
    if extra || nav.find("toolbarItems/*").is_some() || item_el.is_none_or(|i| !i.kids.is_empty() || sorted_set(i.attr_names()) != ["id", "key"]) {
        refuse!("<navigationController>/root navigationItem shape not supported ({where_})");
    }
    let mut b = B::new(ctx);
    let root_obj = b.new_obj("NSObject");
    let top = b.new_obj("NSArray");
    let sb_child = b.proxy("UIStoryboardPlaceholder");
    let fo = b.proxy("IBFilesOwner");
    let fr = b.proxy("IBFirstResponder");
    let sb_nav = b.proxy("UIStoryboardPlaceholder");
    let nav_sw = b.new_obj("UIClassSwapper");
    let children = b.new_obj("NSMutableArray");
    let vc_sw = b.new_obj("UIClassSwapper");
    let item = b.new_obj("UINavigationItem");
    let empty = b.new_obj("NSArray");
    let ext = b.new_obj("NSDictionary");
    let nib_name = b.string(root_view_nib);
    let cls_name = b.string(&swift_class(&b.ctx, root).unwrap_or("UIViewController".into()));
    let orig_name = b.string("UIViewController");
    let vcs = b.new_obj("NSMutableArray");
    let bar = b.new_obj("UINavigationBar");
    let hugging = b.string("{250, 250}");
    let items = b.new_obj("NSMutableArray");
    let nav_cls = b.string("UINavigationController");
    let objarr = b.new_obj("NSArray");
    let conn_arr = b.new_obj("NSArray");
    let c1 = b.new_obj("UIRuntimeOutletConnection");
    let storyboard = b.string("storyboard");
    let c2 = b.new_obj("UIRuntimeOutletConnection");
    let c3 = b.new_obj("UIRuntimeOutletConnection");
    let scene_vc = b.string("sceneViewController");
    b.add_ref(nav_sw, "UIChildViewControllers", children);
    b.add_i8(nav_sw, "UIKeyAutomaticallyAdjustsScrollViewInsets", 0);
    b.add_ref(nav_sw, "UIViewControllers", vcs);
    b.add_ref(nav_sw, "UINavigationBar", bar);
    b.add_ref(nav_sw, "UIClassName", nav_cls);
    b.add_ref(nav_sw, "UIOriginalClassName", nav_cls);
    b.fill(children, &[vc_sw]);
    b.add_ref(vc_sw, "UINavigationItem", item);
    b.add_ref(vc_sw, "UIExternalObjectsTableForViewLoading", ext);
    b.add_ref(vc_sw, "UINibName", nib_name);
    b.add_ref(vc_sw, "UIParentViewController", nav_sw);
    b.add_ref(vc_sw, "UIClassName", cls_name);
    b.add_ref(vc_sw, "UIOriginalClassName", orig_name);
    b.add_ref(item, "UICenterItemGroups", empty);
    b.add_i8(item, "UILargeTitleDisplayMode", 0);
    b.add_ref(item, "UINavigationBar", bar);
    b.fill(empty, &[]);
    b.add_bool(ext, "NSInlinedValue", false);
    b.fill(vcs, &[vc_sw]);
    nav_bar(&mut b, bar, items, hugging, item, nav_sw, rect, false, where_)?;
    b.fill(top, &[sb_child, fo, fr, sb_nav, nav_sw]);
    b.fill(objarr, &[sb_child, fo, fr, sb_nav, nav_sw, bar, vc_sw, item]);
    b.fill(conn_arr, &[c1, c2, c3]);
    for (c, label, src, dst) in [(c1, storyboard, nav_sw, sb_nav), (c2, storyboard, vc_sw, sb_child), (c3, scene_vc, fo, nav_sw)] {
        b.add_ref(c, "UILabel", label);
        b.add_ref(c, "UISource", src);
        b.add_ref(c, "UIDestination", dst);
    }
    b.add_ref(root_obj, "UINibTopLevelObjectsKey", top);
    b.add_ref(root_obj, "UINibObjectsKey", objarr);
    b.add_ref(root_obj, "UINibConnectionsKey", conn_arr);
    b.root_tail(root_obj, empty, None);
    Ok((b.finalize()?, format!("UINavigationController-{}", none(nav.get("id")))))
}

/// A navigation controller scene with a storyboardIdentifier
fn scene_nav_nib_ident(ctx: &Ctx, nav: &El, root_vc: &El, root_view_nib: &str, where_: &str) -> R<(Vec<u8>, String)> {
    if !nav.unknown_attrs(&["storyboardIdentifier", "id", "sceneMemberID"]).is_empty() {
        refuse!("<navigationController> attributes {} not supported ({where_})", repr_dict(&nav.attrs));
    }
    let Some(bar_el) = nav
        .find("navigationBar[@key='navigationBar']")
        .filter(|b| b.unknown_attrs(&["key", "contentMode", "id", "insetsLayoutMarginsFromSafeArea"]).is_empty() && b.get("contentMode") == Some("scaleToFill"))
    else {
        refuse!("<navigationController> needs a plain navigationBar ({where_})")
    };
    let rect = bar_el.find("rect[@key='frame']");
    let mask = bar_el.find("autoresizingMask[@key='autoresizingMask']");
    let (Some(rect), Some(_)) = (rect, mask.filter(|m| m.attr_names() == ["key"])) else { refuse!("<navigationBar> frame/autoresizingMask not supported ({where_})") };
    if nav.kids.iter().any(|c| c.tag != "navigationBar" && c.tag != "connections") || nav.find("connections/segue").is_none() {
        refuse!("<navigationController> shape not supported ({where_})");
    }
    let mut b = B::new(ctx);
    let root_obj = b.new_obj("NSObject");
    let top = b.new_obj("NSArray");
    let sb_child = b.proxy("UIStoryboardPlaceholder");
    let fo = b.proxy("IBFilesOwner");
    let fr = b.proxy("IBFirstResponder");
    let sb_nav = b.proxy("UIStoryboardPlaceholder");
    let nav_sw = b.new_obj("UIClassSwapper");
    let nav_ident = b.string(nav.get("storyboardIdentifier").unwrap());
    let children = b.new_obj("NSMutableArray");
    // the swappers: the root's navigation item and bar items, the external objects table, children and class names
    let vc_sw = b.new_obj("UIClassSwapper");
    let Some(nav_el) = root_vc.find("navigationItem[@key='navigationItem']") else { return crash("'NoneType' object has no attribute 'attrib'") };
    let (item, bar_items) = nav_item(&mut b, nav_el, where_)?;
    if bar_items.iter().any(|(e, _)| has_uda(e)) {
        refuse!("bar item runtime attributes in a navigation scene unsupported ({where_})");
    }
    let ext = b.array("NSDictionary", &[]);
    let upstream = b.string("UpstreamPlaceholder-1");
    let nib_name = b.string(root_view_nib);
    let ident = b.string(root_vc.get("storyboardIdentifier").filter(|i| !i.is_empty()).unwrap_or(""));
    let cls_name = b.string(&swift_class(&b.ctx, root_vc).unwrap_or("UIViewController".into()));
    let orig_name = b.string(get(&VC_ORIGINAL_CLASS, &root_vc.tag).unwrap_or("UIViewController"));
    let vcs = b.new_obj("NSMutableArray");
    let bar = b.new_obj("UINavigationBar");
    b.add_ref(item, "UINavigationBar", bar);
    let hugging = b.string("{250, 250}");
    let items = b.new_obj("NSMutableArray");
    let nav_cls = b.string("UINavigationController");
    b.add_ref(nav_sw, "UIStoryboardIdentifier", nav_ident);
    b.add_ref(nav_sw, "UIChildViewControllers", children);
    b.add_ref(nav_sw, "UIViewControllers", vcs);
    b.add_ref(nav_sw, "UINavigationBar", bar);
    b.add_ref(nav_sw, "UIClassName", nav_cls);
    b.add_ref(nav_sw, "UIOriginalClassName", nav_cls);
    b.fill(children, &[vc_sw]);
    b.add_ref(vc_sw, "UINavigationItem", item);
    b.add_ref(vc_sw, "UIExternalObjectsTableForViewLoading", ext);
    b.push(ext, upstream);
    b.push(ext, vc_sw);
    b.add_ref(vc_sw, "UINibName", nib_name);
    b.add_ref(vc_sw, "UIStoryboardIdentifier", ident);
    b.add_ref(vc_sw, "UIParentViewController", nav_sw);
    if root_vc.get("clearsSelectionOnViewWillAppear") == Some("NO") {
        b.add_bool(vc_sw, "UIClearsSelectionOnViewWillAppear", true);
    }
    b.add_ref(vc_sw, "UIClassName", cls_name);
    b.add_ref(vc_sw, "UIOriginalClassName", orig_name);
    b.fill(vcs, &[vc_sw]);
    nav_bar(&mut b, bar, items, hugging, item, nav_sw, rect, bar_el.has("insetsLayoutMarginsFromSafeArea"), where_)?;
    // connections: the three outlets, then one event per bar button item action
    let objarr = b.new_obj("NSArray");
    let conn_arr = b.array("NSArray", &[]);
    let c1 = b.new_obj("UIRuntimeOutletConnection");
    let storyboard = b.string("storyboard");
    for (k, v) in [("UILabel", storyboard), ("UISource", nav_sw), ("UIDestination", sb_nav)] {
        b.add_ref(c1, k, v);
    }
    let c2 = b.new_obj("UIRuntimeOutletConnection");
    for (k, v) in [("UILabel", storyboard), ("UISource", vc_sw), ("UIDestination", sb_child)] {
        b.add_ref(c2, k, v);
    }
    let c3 = b.new_obj("UIRuntimeOutletConnection");
    let scene_vc = b.string("sceneViewController");
    for (k, v) in [("UILabel", scene_vc), ("UISource", fo), ("UIDestination", nav_sw)] {
        b.add_ref(c3, k, v);
    }
    for c in [c1, c2, c3] {
        b.push(conn_arr, c);
    }
    for (el, button) in &bar_items {
        for ac in el.findall("connections/action") {
            if ac.get("destination") != root_vc.get("id") || ac.has("eventType") {
                refuse!("<barButtonItem> action {} unsupported ({where_})", repr_dict(&ac.attrs));
            }
            let e = b.new_obj("UIRuntimeEventConnection");
            let Some(sel) = ac.get("selector") else { return crash("'NoneType' object has no attribute 'encode'") };
            b.add_str(e, "UILabel", sel);
            b.add_ref(e, "UISource", *button);
            b.add_ref(e, "UIDestination", vc_sw);
            b.push(conn_arr, e);
        }
    }
    let empty = b.empty_array();
    let top_refs = [sb_child, fo, fr, sb_nav, nav_sw];
    b.fill(top, &top_refs);
    let mut obj_refs = top_refs.to_vec();
    obj_refs.extend([bar, vc_sw, item]);
    obj_refs.extend(bar_items.iter().map(|(_, o)| *o));
    b.fill(objarr, &obj_refs);
    b.add_ref(root_obj, "UINibTopLevelObjectsKey", top);
    b.add_ref(root_obj, "UINibObjectsKey", objarr);
    b.add_ref(root_obj, "UINibConnectionsKey", conn_arr);
    b.root_tail(root_obj, empty, None);
    Ok((b.finalize()?, nav.get("storyboardIdentifier").unwrap().into()))
}

// ---------------------------------------------------------------- table views

const TABLE_ATTRS: &[&str] =
    &["key", "clipsSubviews", "contentMode", "alwaysBounceVertical", "dataMode", "style", "separatorStyle", "rowHeight", "estimatedRowHeight", "sectionHeaderHeight", "sectionFooterHeight", "id"];

/// What a table view scene nib needs from its table
struct TableData<'a> {
    tv: usize,
    mode: String,
    ds: Option<usize>,
    tv_conns: Vec<Option<String>>,
    /// (label, source, destination, section, reversed row)
    outlets: Vec<(String, usize, usize, usize, usize)>,
    /// (selector, source, destination id or object, event mask)
    events: Vec<(P, P, P, i64)>,
    sections: Vec<usize>,
    swappers: Vec<usize>,
    decoded: Vec<(usize, Vec<usize>)>,
    cons: Vec<usize>,
    footer: Option<usize>,
    footer_tail: Vec<usize>,
    cell_uda: Vec<(&'a El, usize)>,
    subview_uda: Vec<(&'a El, usize)>,
}

fn table_view<'a>(b: &mut B<'a>, tv: &'a El, where_: &str, res: &'a Res, id_map: &mut Ids<'a>, device_size: Option<(f64, f64)>) -> R<TableData<'a>> {
    let unknown = tv.unknown_attrs(TABLE_ATTRS);
    if !unknown.is_empty() {
        refuse!("<tableView> has unsupported attribute(s) {} ({where_})", repr_list(&unknown));
    }
    let mode = attr(tv, "dataMode", where_)?.to_string();
    let (tv_style, ui_style) = match tv.get("style").unwrap_or("plain") {
        "plain" => (0, 0),
        "grouped" => (1, 1),
        "insetGrouped" => (2, 1),
        _ => refuse!("<tableView> style={} not supported ({where_})", repr_opt(tv.get("style"))),
    };
    let sep_style = match tv.get("separatorStyle").unwrap_or("default") {
        "none" => 0,
        "default" | "singleLine" => 1,
        _ => refuse!("<tableView> separatorStyle={} not supported ({where_})", repr_opt(tv.get("separatorStyle"))),
    };
    if let Some(x) = tv.kids.iter().find(|x| !["rect", "autoresizingMask", "color", "sections", "prototypes", "connections", "view"].contains(&x.tag.as_str())) {
        refuse!("<tableView> has unsupported <{}> ({where_})", x.tag);
    }
    let o = b.new_obj("UITableView");
    // the scroll-view base: a root table compiles at the full device size
    let (bounds, c) = match device_size {
        Some((w, h)) => ([0.0, 0.0, w, h], [w / 2.0, h / 2.0]),
        None => bounds_center(tv)?,
    };
    b.add_geom(o, "UIBounds", &bounds);
    b.add_geom(o, "UICenter", &c);
    if let Some(color) = tv.find("color[@key='backgroundColor']") {
        let Some(sc) = color.get("systemColor") else { refuse!("<{}> backgroundColor must be a systemColor ({where_})", tv.tag) };
        let c = build_color(b, sc, where_, Some(res))?;
        b.add_ref(o, "UIBackgroundColor", c);
    }
    b.add_bool(o, "UIDeepDrawRect", false);
    b.add_bool(o, "UIOpaque", false);
    if let Some(m) = tv.get("multipleTouchEnabled") {
        b.add_bool(o, "UIMultipleTouchEnabled", m != "YES");
    }
    b.add_bool(o, "UIAutoresizeSubviews", false);
    let mut mask = 0;
    if let Some(m) = tv.find("autoresizingMask[@key='autoresizingMask']") {
        mask = [("widthSizable", 2), ("heightSizable", 16)].iter().filter(|(k, _)| m.get(k) == Some("YES")).map(|(_, v)| v).sum();
        if !m.unknown_attrs(&["key", "widthSizable", "heightSizable"]).is_empty() {
            refuse!("<{}> autoresizingMask has unsupported flags ({where_})", tv.tag);
        }
    }
    if mask != 18 {
        refuse!("<{}> expects a width+height autoresizing mask ({where_})", tv.tag);
    }
    b.add_i8(o, "UIAutoresizingMask", mask);
    if let Some(cs) = tv.get("clipsSubviews") {
        b.add_bool(o, "UIClipsToBounds", cs != "YES");
    }
    view_tail(b, o);
    if tv.find("view[@key='tableFooterView']").is_none() && tv.find("color[@key='backgroundColor']").is_none() {
        let c = build_color(b, "systemGroupedBackgroundColor", where_, Some(res))?;
        b.insert(o, 2, "UIBackgroundColor", Val::Ref(c));
    }
    b.add_i8(o, "UIScrollViewIndicatorInsetAdjustmentBehavior", 1);
    b.add_bool(o, "UIBouncesZoom", false);
    if let Some(v) = tv.get("alwaysBounceVertical") {
        if v != "YES" {
            refuse!("<{}> alwaysBounceVertical={} not supported ({where_})", tv.tag, repr_str(v));
        }
        b.add_bool(o, "UIAlwaysBounceVertical", false);
    }
    b.add_i8(o, "UIScrollViewContentInsetAdjustmentBehavior", 0);
    for (k, v) in [("UITableViewStyle", tv_style), ("UIStyle", ui_style), ("UISeparatorStyle", sep_style), ("UISeparatorStyleIOS5AndLater", sep_style)] {
        b.add_i8(o, k, v);
    }
    b.add_bool(o, "UIPrefetchingEnabled", false);
    for (k, a) in [("UIRowHeight", "rowHeight"), ("UISectionHeaderHeight", "sectionHeaderHeight"), ("UISectionFooterHeight", "sectionFooterHeight"), ("UIEstimatedRowHeight", "estimatedRowHeight")] {
        b.add_f32(o, k, pf(Some(tv.get(a).unwrap_or("-1")))?);
    }
    b.add_f32(o, "UIEstimatedSectionHeaderHeight", 0.0);
    b.add_f32(o, "UIEstimatedSectionFooterHeight", 0.0);
    b.add_f64(o, "UIFillerRowHeight", 0.0);
    b.add_f64(o, "UISectionHeaderTopPadding", -1.0);
    b.add_bool(o, "UIInsetsContentViewsToSafeArea", false);
    let mut d = TableData {
        tv: o,
        mode: mode.clone(),
        ds: None,
        tv_conns: vec![],
        outlets: vec![],
        events: vec![],
        sections: vec![],
        swappers: vec![],
        decoded: vec![],
        cons: vec![],
        footer: None,
        footer_tail: vec![],
        cell_uda: vec![],
        subview_uda: vec![],
    };
    for c in tv.findall("connections/outlet") {
        let prop = c.get("property");
        if !matches!(prop, Some("dataSource" | "delegate")) {
            refuse!("<tableView> outlet {} not supported ({where_})", repr_opt(prop));
        }
        d.tv_conns.push(prop.map(String::from));
    }
    // the footer subtree is made right after the table's subviews array, before the data source and sections
    if let Some(footer) = tv.find("view[@key='tableFooterView']") {
        let subs = b.array("NSMutableArray", &[]);
        let (f, fdecode, _, fevents, _) = xib::build_view(b, footer, where_, Some(res), false, id_map)?;
        id_map.insert(footer.get("id").unwrap_or("").into(), f);
        if let Some(cy) = b.ctx.nav_bar_center_y {
            // Apple re-anchors the static-table footer under the navigation bar
            let [_, _, fw, _] = frame(footer)?;
            b.objs[f].values[1] = ("UICenter".into(), super::geom(&[fw / 2.0, cy]));
        }
        b.push(subs, f);
        d.footer = Some(f);
        let is_con = |b: &B, x: &usize| b.objs.get(*x).is_some_and(|o| o.cls == "NSLayoutConstraint");
        d.footer_tail = fdecode[1..].iter().filter(|x| is_con(b, x)).chain(fdecode[1..].iter().filter(|x| !is_con(b, x))).copied().collect();
        b.insert(o, 2, "UISubviews", Val::Ref(subs));
        let c = build_color(b, "systemGroupedBackgroundColor", where_, Some(res))?;
        b.insert(o, 3, "UIBackgroundColor", Val::Ref(c));
        b.add_ref(o, "UITableFooterView", f);
        for [sel, src, dst, ev] in fevents {
            let Some(mask) = mask_of(&ev) else { refuse!("footer action eventType {} not supported ({where_})", ev.repr()) };
            d.events.push((sel, src, dst, mask));
        }
    }
    match mode.as_str() {
        "static" => {
            let ds = b.new_obj("UITableViewDataSource");
            let sections = b.array("NSArray", &[]);
            b.add_ref(ds, "UITableSections", sections);
            for (si, sec_el) in tv.findall("sections/tableViewSection").into_iter().enumerate() {
                let sec = b.new_obj("UITableViewSection");
                d.sections.push(sec);
                if let Some(h) = sec_el.get("headerTitle") {
                    if !sec_el.unknown_attrs(&["headerTitle", "id"]).is_empty() {
                        refuse!("<tableViewSection> unsupported attributes ({where_})");
                    }
                    let t = localizable(b, h, Some(format!("{}.headerTitle", none(sec_el.get("id")))));
                    b.add_ref(sec, "UITableSectionHeaderTitle", t);
                } else if !sec_el.unknown_attrs(&["id"]).is_empty() {
                    refuse!("<tableViewSection> unsupported attributes ({where_})");
                }
                let rows = b.array("NSArray", &[]);
                b.add_ref(sec, "UITableSectionRows", rows);
                let cells = sec_el.findall("cells/tableViewCell");
                let n = cells.len();
                for (ri, cell_el) in cells.into_iter().enumerate() {
                    // within a section Apple lists the last row's connections first
                    table_row(b, cell_el, si, n - 1 - ri, &mut d, where_, res, id_map, rows)?;
                }
                b.push(sections, sec);
            }
            d.ds = Some(ds);
        }
        "prototypes" => {
            if !tv.findall("sections/tableViewSection").is_empty() {
                refuse!("<tableView> prototypes with sections not supported ({where_})");
            }
            let nibs = b.array("NSMutableDictionary", &[]);
            let mut pairs = vec![];
            for cell_el in tv.findall("prototypes/tableViewCell") {
                let reuse = attr(cell_el, "reuseIdentifier", where_)?;
                pairs.push((reuse, embedded_table_cell(&b.ctx, cell_el, where_, res)?));
            }
            for (reuse, arch) in &pairs {
                let s = b.string(reuse);
                let nib = b.new_obj("UINib");
                b.add_bool(nib, "captureEnclosingNIBBundleOnDecode", false);
                let data = b.new_obj("NSData");
                b.add(data, "NS.bytes", Val::Data(arch.clone()));
                b.add_ref(nib, "archiveData", data);
                b.push(nibs, s);
                b.push(nibs, nib);
            }
            let ext = b.array("NSMutableDictionary", &[]);
            for (reuse, _) in &pairs {
                let s = b.string(reuse);
                let md = b.array("NSMutableDictionary", &[]);
                b.push(ext, s);
                b.push(ext, md);
            }
            b.add_ref(o, "UITableViewCellPrototypeNibs", nibs);
            b.add_ref(o, "UITableViewCellPrototypeNibExternalObjects", ext);
        }
        m => refuse!("<tableView> dataMode={} not supported ({where_})", repr_str(m)),
    }
    b.add_i8(o, "UISeparatorInsetReference", 0);
    Ok(d)
}

fn mask_of(ev: &P) -> Option<i64> {
    match ev {
        P::S(Some(e)) => get(&EVENT_MASKS, e),
        _ => None,
    }
}

/// One static row: the cell, its outlets and actions
#[allow(clippy::too_many_arguments)]
fn table_row<'a>(b: &mut B<'a>, cell_el: &'a El, si: usize, row_key: usize, d: &mut TableData<'a>, where_: &str, res: &'a Res, id_map: &mut Ids<'a>, rows: usize) -> R<()> {
    let row = b.new_obj("UITableViewRow");
    let Cell { obj: sw, decode, outlets, events, pairs, cv, kids } = xib::build_cell(b, cell_el, where_, Some(res), id_map)?;
    d.cell_uda.extend(pairs.iter().filter(|(_, t)| *t == sw));
    d.subview_uda.extend(pairs.iter().filter(|(_, t)| *t != sw));
    for (prop, dst) in outlets {
        d.outlets.push((prop, sw, dst, si, row_key));
    }
    for [sel, src, dst, ev] in events {
        let Some(mask) = mask_of(&ev) else { refuse!("action eventType {} not supported at cell {} ({where_})", ev.repr(), repr_opt(cell_el.get("id"))) };
        d.events.push((sel, src, dst, mask));
    }
    b.add_ref(row, "UITableRowCell", sw);
    b.add_f32(row, "UITableRowHeight", -1.0);
    b.push(rows, row);
    d.swappers.push(sw);
    d.decoded.push((cv, kids.clone()));
    for x in decode {
        if x == xib::NESTED {
            return crash("unhashable type: 'list'");
        }
        if x != sw && x != cv && !kids.contains(&x) {
            d.cons.push(x);
        }
    }
    Ok(())
}

/// A prototype <tableViewCell> compiled to a standalone NIBArchive the storyboard embeds
fn embedded_table_cell(ctx: &Ctx, cell_el: &El, where_: &str, res: &Res) -> R<Vec<u8>> {
    let mut b = B::new(ctx);
    let root = b.new_obj("NSObject");
    let top = b.new_obj("NSArray");
    let fo = b.proxy("IBFilesOwner");
    let fr = b.proxy("IBFirstResponder");
    let c = xib::build_cell(&mut b, cell_el, where_, Some(res), &mut HashMap::new())?;
    b.fill(top, &[fo, fr, c.obj]);
    let mut items = vec![fo, fr, c.obj, c.cv];
    items.extend(&c.kids);
    let objarr = b.array("NSArray", &items);
    for x in &c.decode {
        if b.objs.get(*x).is_some_and(|o| o.cls == "NSLayoutConstraint") {
            b.push(objarr, *x);
        }
    }
    let conn_arr = b.array("NSArray", &[]);
    for (prop, dst) in &c.outlets {
        let o = outlet(&mut b, prop, c.obj, *dst);
        b.push(conn_arr, o);
    }
    for [sel, src, _dst, ev] in &c.events {
        let Some(mask) = mask_of(ev) else { refuse!("action eventType {} not supported ({where_})", ev.repr()) };
        let e = b.new_obj("UIRuntimeEventConnection");
        let P::S(Some(sel)) = sel else { return crash("'NoneType' object has no attribute 'encode'") };
        b.add_str(e, "UILabel", sel);
        b.add_ref(e, "UISource", src.obj()?);
        b.add_ref(e, "UIDestination", c.obj);
        b.add_int_fit(e, "UIEventMask", mask);
        b.push(conn_arr, e);
    }
    let empty = if c.outlets.is_empty() && c.events.is_empty() { conn_arr } else { b.array("NSArray", &[]) };
    b.add_ref(root, "UINibTopLevelObjectsKey", top);
    b.add_ref(root, "UINibObjectsKey", objarr);
    b.add_ref(root, "UINibConnectionsKey", conn_arr);
    b.root_tail(root, empty, None);
    b.finalize()
}

/// A table view controller scene's view nib
fn scene_table_view_nib(ctx: &Ctx, vc: &El, view: &El, where_: &str, res: &Res, device_size: Option<(f64, f64)>) -> R<Vec<u8>> {
    let mut b = B::new(ctx);
    let root = b.new_obj("NSObject");
    let top = b.new_obj("NSArray");
    let fo = b.proxy("IBFilesOwner");
    let fr = b.proxy("IBFirstResponder");
    let up = b.proxy("UpstreamPlaceholder-1");
    let mut ids: Ids = HashMap::new();
    let d = table_view(&mut b, view, where_, res, &mut ids, device_size)?;
    // decode: proxies, table, data source; a static table adds footer, sections, footer tail, swappers, subtrees, tails
    let mut tops = vec![fo, fr, up, d.tv];
    tops.extend(d.ds);
    b.fill(top, &tops);
    let mut decode = tops;
    if d.mode == "static" {
        decode.extend(d.footer);
        decode.extend(&d.sections);
        decode.extend(&d.footer_tail);
        decode.extend(&d.swappers);
        for (cv, kids) in &d.decoded {
            decode.push(*cv);
            decode.extend(kids);
        }
        decode.extend(&d.cons);
    }
    let objarr = b.array("NSArray", &decode);
    // outlets: staticDataSource first, the rest by label (sections forward, rows reversed), the view outlet last
    let mut conns: Vec<Conn> = vec![];
    if let Some(ds) = d.ds {
        conns.push((Some("staticDataSource".into()), fo, ds, None));
    }
    for p in &d.tv_conns {
        conns.push((p.clone(), d.tv, up, None));
    }
    for oc in vc.findall("connections/outlet") {
        let (prop, dst_id) = (oc.get("property"), oc.get("destination"));
        let Some(&dst) = dst_id.and_then(|i| ids.get(i)) else { refuse!("{where_}: outlet {} destination {} is not in this scene's view", repr_opt(prop), repr_opt(dst_id)) };
        conns.push((prop.map(String::from), up, dst, None));
    }
    for (prop, src, dst, si, rk) in &d.outlets {
        conns.push((Some(prop.clone()), *src, *dst, Some((*si, *rk))));
    }
    if !conns.iter().any(|c| c.0.as_deref() == Some("view")) {
        conns.push((Some("view".into()), fo, d.tv, None));
    }
    let is = |c: &(Option<String>, usize, usize, Option<(usize, usize)>), l: &str| c.0.as_deref() == Some(l);
    let mut mid: Vec<_> = conns.iter().filter(|c| !is(c, "staticDataSource") && !is(c, "view")).cloned().collect();
    if mid.len() > 1 && mid.iter().any(|c| c.0.is_none()) {
        return crash("'<' not supported between instances of 'NoneType' and 'str'");
    }
    mid.sort_by_key(|c| (c.0.clone(), c.3.map_or((-1i64, 0i64), |(s, r)| (s as i64, r as i64))));
    let ordered: Vec<_> = conns.iter().filter(|c| is(c, "staticDataSource")).cloned().chain(mid).chain(conns.iter().filter(|c| is(c, "view")).cloned()).collect();
    let conn_arr = b.array("NSArray", &[]);
    for (label, src, dst, _) in &ordered {
        let c = outlet(&mut b, label_of(label)?, *src, *dst);
        b.push(conn_arr, c);
    }
    let events = super::sort_by_opt(&d.events, |e| match &e.0 {
        P::S(s) => s.clone(),
        P::O(_) => None,
    })?;
    for (sel, src, dst, mask) in events {
        // destinations outside this scene's view (the controller) are the Upstream placeholder
        let dst = match dst {
            P::S(Some(id)) => ids.get(&id).copied().unwrap_or(up),
            P::S(None) => up,
            P::O(o) => o,
        };
        let c = b.new_obj("UIRuntimeEventConnection");
        let P::S(Some(sel)) = sel else { return crash("'NoneType' object has no attribute 'encode'") };
        b.add_str(c, "UILabel", &sel);
        b.add_ref(c, "UISource", src.obj()?);
        b.add_ref(c, "UIDestination", dst);
        b.add_int_fit(c, "UIEventMask", mask);
        b.push(conn_arr, c);
    }
    let empty = b.array("NSArray", &[]);
    let mut kv = None;
    if !b.kv_pairs.is_empty() || !d.cell_uda.is_empty() || !d.subview_uda.is_empty() {
        let arr = b.array("NSArray", &[]);
        // cell-level runtime attributes precede the generated cell-frame pairs
        let mut pairs = vec![];
        for (el, t) in &d.cell_uda {
            pairs.extend(uda_build(&mut b, el, *t, Some(res))?);
        }
        for (el, t) in &d.subview_uda {
            b.kv_pairs.push(Kv::Uda(el, *t));
        }
        let mut kvs = std::mem::take(&mut b.kv_pairs);
        kvs.sort_by_key(|k| match k {
            Kv::Rect(t, _) | Kv::Uda(_, t) => *t,
        });
        for k in kvs {
            match k {
                Kv::Uda(el, t) => pairs.extend(uda_build(&mut b, el, t, Some(res))?),
                Kv::Rect(t, rect) => {
                    let p = b.new_obj("UINibKeyValuePair");
                    b.add_ref(p, "UIObject", t);
                    let v = b.new_obj("NSValue");
                    b.add_i8(v, "NS.special", 3);
                    b.add_str(v, "NS.rectval", &rect);
                    b.add_ref(p, "UIValue", v);
                    b.add_str(p, "UIKeyPath", "frame");
                    pairs.push(p);
                }
            }
        }
        pairs.iter().for_each(|p| b.push(arr, *p));
        kv = Some(arr);
    }
    b.add_ref(root, "UINibTopLevelObjectsKey", top);
    b.add_ref(root, "UINibObjectsKey", objarr);
    b.add_ref(root, "UINibConnectionsKey", conn_arr);
    b.root_tail(root, empty, kv);
    b.finalize()
}

// ---------------------------------------------------------------- the .storyboardc

/// A dict-like list keyed by optional ids (Python dicts keyed by `el.get("id")`)
type OptMap<'e, V> = Vec<(Option<&'e str>, V)>;

fn opt_get<'m, V>(m: &'m OptMap<V>, k: Option<&str>) -> Option<&'m V> {
    m.iter().find(|(x, _)| *x == k).map(|(_, v)| v)
}

fn opt_set<'e, V>(m: &mut OptMap<'e, V>, k: Option<&'e str>, v: V) {
    match m.iter_mut().find(|(x, _)| *x == k) {
        Some(slot) => slot.1 = v,
        None => m.push((k, v)),
    }
}

fn write_nib(dir: &str, name: &str, data: &[u8]) -> R<()> {
    let p = std::path::Path::new(dir).join(format!("{name}.nib"));
    std::fs::write(&p, data).map_err(|e| Fail::Crash(super::oserror(&e, &p.to_string_lossy())))
}

pub fn compile(ctx: &mut Ctx, doc: &El, path: &str, dir: &str) -> R<String> {
    let res = xib::color_resources(doc, path)?;
    let device_size = resolve_device_size(doc.find("device"), path)?;
    let scenes = doc.findall("scenes/scene");
    if scenes.is_empty() {
        refuse!("{path}: no scenes");
    }
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let name = match name.rfind('.') {
        Some(i) if i > 0 && !name[..i].chars().all(|c| c == '.') => &name[..i],
        _ => name,
    };
    let sbc = std::path::Path::new(dir).join(format!("{name}.storyboardc")).to_string_lossy().into_owned();
    std::fs::create_dir_all(&sbc).map_err(|e| Fail::Crash(super::oserror(&e, &sbc)))?;
    let where_ = path.rsplit(['/', '\\']).next().unwrap_or(path).to_string();
    // navigation and split controllers hold their child controllers in their own nib
    let mut embedded: OptMap<Option<&str>> = vec![];
    let mut splits: OptMap<Vec<Option<&str>>> = vec![];
    for scene in &scenes {
        if let Some(nav) = scene.find("objects/navigationController") {
            let segues = nav.findall("connections/segue");
            if segues.len() != 1 || segues[0].get("kind") != Some("relationship") || segues[0].get("relationship") != Some("rootViewController") {
                refuse!("{where_}: navigationController {} needs exactly one rootViewController", none(nav.get("id")));
            }
            opt_set(&mut embedded, segues[0].get("destination"), nav.get("id"));
        }
        if let Some(split) = scene.find("objects/splitViewController") {
            let kids = split_children(split, &where_)?;
            for k in &kids {
                opt_set(&mut embedded, *k, split.get("id"));
            }
            opt_set(&mut splits, split.get("id"), kids);
        }
    }
    let mut vcs: OptMap<&El> = vec![];
    for tag in ["viewController", "tableViewController", "collectionViewController"] {
        for vc in doc.findall(&format!("scenes/scene/objects/{tag}")) {
            opt_set(&mut vcs, vc.get("id"), vc);
        }
    }
    ctx.nav_bar_center_y = None;
    if let Some(nav) = scenes.iter().find_map(|s| s.find("objects/navigationController")) {
        if let Some(y) = nav.find("navigationBar[@key='navigationBar']/rect[@key='frame']").and_then(|r| r.get("y")) {
            ctx.nav_bar_center_y = Some(pf(Some(y))? + 27.0);
        }
    }
    let mut identifiers: Vec<String> = vec![];
    let mut id_to_name: OptMap<String> = vec![];
    for scene in &scenes {
        let objs = scene.find("objects");
        if let Some(nav) = objs.and_then(|o| o.find("navigationController")) {
            let root_id = embedded.iter().find(|(_, v)| *v == nav.get("id")).and_then(|(k, _)| *k);
            let Some(root) = opt_get(&vcs, root_id).copied() else { refuse!("{where_}: navigationController {} root not found", none(nav.get("id"))) };
            let Some(root_view) = root.find("*[@key='view']") else { return crash("'NoneType' object has no attribute 'get'") };
            let view_nib = format!("{}-view-{}", none(root.get("id")), none(root_view.get("id")));
            let (arch, vc_name) = if nav.get("storyboardIdentifier").is_some_and(|i| !i.is_empty()) {
                scene_nav_nib_ident(ctx, nav, root, &view_nib, &where_)?
            } else {
                scene_nav_nib(ctx, nav, root, &view_nib, &where_)?
            };
            write_nib(&sbc, &vc_name, &arch)?;
            if !identifiers.contains(&vc_name) {
                identifiers.push(vc_name.clone());
            }
            opt_set(&mut id_to_name, nav.get("id"), vc_name);
            continue;
        }
        if let Some(split) = objs.and_then(|o| o.find("splitViewController")) {
            let ids = opt_get(&splits, split.get("id")).cloned().unwrap_or_default();
            let mut kids = vec![];
            for k in &ids {
                let Some(vc) = opt_get(&vcs, *k) else { return crash(format!("KeyError: {}", repr_opt(*k))) };
                kids.push(*vc);
            }
            let (arch, vc_name) = scene_split_nib(ctx, split, &kids, &where_)?;
            write_nib(&sbc, &vc_name, &arch)?;
            if !identifiers.contains(&vc_name) {
                identifiers.push(vc_name.clone());
            }
            opt_set(&mut id_to_name, split.get("id"), vc_name);
            continue;
        }
        let Some(vc) = ["viewController", "tableViewController", "collectionViewController"].iter().find_map(|t| objs.and_then(|o| o.find(t))) else {
            refuse!("{where_}: scene has no viewController (unsupported scene kind)")
        };
        let Some(view) = vc.find("*[@key='view']").filter(|v| id(v).is_some()) else { refuse!("{where_}: viewController has no keyed view") };
        let Some(vc_id) = id(vc) else { refuse!("{where_}: viewController has no id") };
        let view_nib = format!("{vc_id}-view-{}", view.get("id").unwrap());
        let fr_id = objs.and_then(|o| o.find("placeholder[@placeholderIdentifier='IBFirstResponder']")).and_then(|p| p.get("id"));
        let varch = match view.tag.as_str() {
            "tableView" => scene_table_view_nib(ctx, vc, view, &where_, &res, device_size.filter(|_| vc.find("simulatedNavigationBarMetrics").is_some()))?,
            "view" | "collectionView" => scene_view_nib(ctx, vc, view, &where_, &res, device_size, fr_id)?,
            t => refuse!("{where_}: unsupported view kind <{t}>"),
        };
        write_nib(&sbc, &view_nib, &varch)?;
        if embedded.iter().any(|(k, _)| *k == Some(vc_id)) && vc.get("storyboardIdentifier").is_none_or(str::is_empty) {
            continue;
        }
        let (arch, vc_name) = scene_vc_nib(ctx, vc, &where_)?;
        write_nib(&sbc, &vc_name, &arch)?;
        if !identifiers.contains(&vc_name) {
            identifiers.push(vc_name.clone());
        }
        opt_set(&mut id_to_name, vc.get("id"), vc_name);
    }
    let entry_id = doc.get("initialViewController").filter(|e| !e.is_empty());
    let alias = match entry_id {
        Some(e) if e.contains('\'') => return crash("invalid predicate"),
        Some(e) => doc.find(&format!("scenes/scene/objects/*[@id='{e}']")).is_some_and(|el| el.has("storyboardIdentifier")),
        None => false,
    };
    let order = keyorder::key_order(&identifiers);
    let entry = entry_id.map(|e| opt_get(&id_to_name, Some(e)).cloned());
    // the file is opened before its bytes are made: a refused plist leaves it empty
    let p = std::path::Path::new(&sbc).join("Info.plist");
    std::fs::write(&p, b"").map_err(|e| Fail::Crash(super::oserror(&e, &p.to_string_lossy())))?;
    let info = info_plist(&order, entry, alias)?;
    std::fs::write(&p, info).map_err(|e| Fail::Crash(super::oserror(&e, &p.to_string_lossy())))?;
    Ok(sbc)
}

fn bplist_dict(keys: &[usize], vals: &[usize], ref_sz: usize) -> Vec<u8> {
    let n = keys.len();
    let mut out = if n <= 14 {
        vec![0xD0 | n as u8]
    } else if n <= 0xFF {
        vec![0xDF, 0x10, n as u8]
    } else if n <= 0xFFFF {
        vec![0xDF, 0x11, (n >> 8) as u8, (n & 0xFF) as u8]
    } else {
        let b = (n as u32).to_be_bytes();
        vec![0xDF, 0x12, b[0], b[1], b[2], b[3]]
    };
    for &r in keys.iter().chain(vals) {
        out.extend(&(r as u64).to_be_bytes()[8 - ref_sz..]);
    }
    out
}

/// The storyboardc Info.plist as a binary plist with pre-order object numbers: the identifier map (keys in __NSSetM
/// order, values the same names), the entry point (aliasing its key object when the entry controller has an explicit
/// storyboardIdentifier) and the version
fn info_plist(order: &[String], entry: Option<Option<String>>, alias: bool) -> R<Vec<u8>> {
    let mut objs: Vec<Vec<u8>> = vec![];
    let s = |objs: &mut Vec<Vec<u8>>, v: &str| -> R<usize> {
        if !v.is_ascii() {
            return crash("'ascii' codec can't encode characters");
        }
        let d = v.as_bytes();
        let mut o = match d.len() {
            n if n <= 14 => vec![0x50 | n as u8],
            n if n < 256 => vec![0x5F, 0x10, n as u8],
            _ => refuse!("Info.plist string too long"),
        };
        o.extend(d);
        objs.push(o);
        Ok(objs.len() - 1)
    };
    let mut top_keys: Vec<&str> = vec!["UIViewControllerIdentifiersToNibNames"];
    if entry.is_some() {
        top_keys.push("UIStoryboardDesignatedEntryPointIdentifier");
    }
    top_keys.push("UIStoryboardVersion");
    objs.push(vec![]);
    let krefs = top_keys.iter().map(|k| s(&mut objs, k)).collect::<R<Vec<_>>>()?;
    let mut vrefs = vec![];
    // the identifier map
    let mi = objs.len();
    objs.push(vec![]);
    let mk = order.iter().map(|k| s(&mut objs, k)).collect::<R<Vec<_>>>()?;
    let mv = order.iter().map(|k| s(&mut objs, k)).collect::<R<Vec<_>>>()?;
    vrefs.push(mi);
    if let Some(entry) = entry {
        let Some(e) = entry else { refuse!("unsupported Info.plist value None") };
        match order.iter().position(|k| *k == e).filter(|_| alias) {
            Some(i) => vrefs.push(mk[i]),
            None => vrefs.push(s(&mut objs, &e)?),
        }
    }
    objs.push(vec![0x10, 1]);
    vrefs.push(objs.len() - 1);
    let ref_sz = if objs.len() <= 0xFF {
        1
    } else if objs.len() <= 0xFFFF {
        2
    } else {
        4
    };
    objs[mi] = bplist_dict(&mk, &mv, ref_sz);
    objs[0] = bplist_dict(&krefs, &vrefs, ref_sz);
    let body: Vec<u8> = objs.concat();
    let off_sz = if 8 + body.len() + objs.len() <= 255 {
        1
    } else if 8 + body.len() <= 0xFFFF {
        2
    } else {
        4
    };
    let mut out = b"bplist00".to_vec();
    out.extend(&body);
    let mut pos = 8usize;
    for o in &objs {
        out.extend(&(pos as u64).to_be_bytes()[8 - off_sz..]);
        pos += o.len();
    }
    out.extend([0, 0, 0, 0, 0, 0, off_sz as u8, ref_sz as u8]);
    out.extend((objs.len() as u64).to_be_bytes());
    out.extend(0u64.to_be_bytes());
    out.extend(((8 + body.len()) as u64).to_be_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::ib::nib::Archive;

    #[test]
    fn info_plist_handles_15_and_150_scenes_cleanly() {
        for count in [15usize, 20, 150] {
            let order: Vec<String> = (0..count).map(|i| format!("Scene{i:03}")).collect();
            let raw = info_plist(&order, Some(Some(order[0].clone())), true).unwrap();
            let val = plist::Value::from_reader(std::io::Cursor::new(&raw)).unwrap();
            let root = val.as_dictionary().unwrap();
            let map = root.get("UIViewControllerIdentifiersToNibNames").unwrap().as_dictionary().unwrap();
            assert_eq!(map.len(), count);
            for name in &order {
                assert_eq!(map.get(name).and_then(plist::Value::as_string), Some(name.as_str()));
            }
            assert_eq!(root.get("UIStoryboardDesignatedEntryPointIdentifier").and_then(plist::Value::as_string), Some("Scene000"));
        }
    }

    #[test]
    fn scene_view_nib_preserves_ibaction_connections_and_embedded_cell_empty_array() {
        let sb = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.Storyboard.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" initialViewController="vc-1">
    <scenes>
        <scene sceneID="sc-1">
            <objects>
                <viewController id="vc-1" sceneMemberID="viewController">
                    <view key="view" contentMode="scaleToFill" id="v-1">
                        <rect key="frame" x="0.0" y="0.0" width="320" height="480"/>
                        <subviews>
                            <button opaque="NO" contentMode="scaleToFill" contentHorizontalAlignment="center" contentVerticalAlignment="center" buttonType="system" lineBreakMode="middleTruncation" id="btn-1">
                                <rect key="frame" x="10" y="10" width="100" height="44"/>
                                <state key="normal" title="Tap"/>
                                <buttonConfiguration key="configuration" style="plain">
                                    <imageReference key="image" image="star" catalog="system"/>
                                    <color key="baseForegroundColor" systemColor="labelColor"/>
                                </buttonConfiguration>
                                <connections>
                                    <action selector="didTap:" destination="vc-1" eventType="touchUpInside" id="act-1"/>
                                    <action selector="responderTap:" destination="fr-1" eventType="touchUpInside" id="act-2"/>
                                </connections>
                            </button>
                        </subviews>
                    </view>
                </viewController>
                <placeholder placeholderIdentifier="IBFirstResponder" id="fr-1" sceneMemberID="firstResponder"/>
            </objects>
        </scene>
    </scenes>
</document>"#;
        let tmp = std::env::temp_dir().join(format!("x86sim-sb-ibaction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let doc = crate::dev::xmltree::parse(sb.as_bytes()).unwrap();
        let sbc = compile(&mut Ctx::default(), &doc, "Actions.storyboard", tmp.to_str().unwrap()).unwrap();
        let nib_bytes = std::fs::read(std::path::Path::new(&sbc).join("vc-1-view-v-1.nib")).unwrap();
        let arch = Archive::parse(&nib_bytes).unwrap();
        let events: Vec<_> = arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIRuntimeEventConnection").collect();
        assert_eq!(events.len(), 2, "expected both VC and FirstResponder @IBAction connections");
        let _ = std::fs::remove_dir_all(&tmp);

        // Prototype tableViewCell with actions and no outlets must not reuse conn_arr for empty root lists.
        let cell_xml = r#"<tableViewCell contentMode="scaleToFill" selectionStyle="default" indentationWidth="10" reuseIdentifier="Cell" customClass="ProtoCell" id="c-1">
            <rect key="frame" x="0.0" y="0.0" width="320" height="44"/>
            <autoresizingMask key="autoresizingMask"/>
            <tableViewCellContentView key="contentView" opaque="NO" clipsSubviews="YES" multipleTouchEnabled="YES" contentMode="center" tableViewCell="c-1" id="cv-1">
                <rect key="frame" x="0.0" y="0.0" width="320" height="44"/>
                <autoresizingMask key="autoresizingMask"/>
                <subviews>
                    <switch opaque="NO" contentMode="scaleToFill" contentHorizontalAlignment="center" contentVerticalAlignment="center" on="YES" id="sw-1">
                        <rect key="frame" x="250" y="6" width="51" height="31"/>
                        <connections>
                            <action selector="toggled:" destination="c-1" eventType="valueChanged" id="sw-act"/>
                        </connections>
                    </switch>
                </subviews>
            </tableViewCellContentView>
        </tableViewCell>"#;
        let cell_el = crate::dev::xmltree::parse(cell_xml.as_bytes()).unwrap();
        let raw = embedded_table_cell(&Ctx::default(), &cell_el, "test", &Res::default()).unwrap();
        let arch = Archive::parse(&raw).unwrap();
        let root_obj = &arch.objects[0];
        let ref_of = |key: &str| {
            root_obj.values.clone().find(|&vi| arch.keys[arch.values[vi].key] == key).map(|vi| arch.values[vi].val.clone())
        };
        assert_ne!(ref_of("UINibConnectionsKey"), ref_of("UINibVisibleWindowsKey"));
    }
}
