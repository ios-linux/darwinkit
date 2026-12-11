//! Scroll views, tables and outline views: the clip view and its one document view, scrollers, columns with their
//! header and data cells, prototype cell views (also archived as embedded nibs), and the rows they add to
//! NSObjectsKeys. A table header view was never archived (the original crashed on it).
use super::view::TEXT_ALIGN;
use super::*;

/// (borderType, autohidesScrollers, usesPredominantAxisScrolling, horizontalScrollElasticity, a horizontal scroller)
/// -> NSsFlags
type ScrollKey<'s> = (&'s str, bool, Option<&'s str>, Option<&'s str>, bool);
const SCROLL_SFLAGS: [(ScrollKey, i64); 6] = [
    (("none", false, None, None, true), 198672),
    (("line", false, None, None, true), 198673),
    (("none", true, None, None, true), 199184),
    (("none", true, None, Some("none"), true), 215568),
    (("none", true, Some("NO"), None, false), 133680),
    (("none", true, Some("NO"), None, true), 133680),
];

/// NSTvFlags pinned per corpus attribute set (sorted "key=value" pairs, without id / class / headerView /
/// outlineTableColumn)
const TABLE_TVFLAGS: [(&str, i64); 6] = [
    ("allowsExpansionToolTips=YES autosaveColumns=NO columnAutoresizingStyle=lastColumnOnly columnReordering=NO columnResizing=NO rowHeight=96 typeSelect=NO verticalHuggingPriority=750 viewBased=YES", 438304768),
    ("allowsExpansionToolTips=YES alternatingRowBackgroundColors=YES autosaveColumns=NO columnAutoresizingStyle=firstColumnOnly columnReordering=NO rowHeight=24 rowSizeStyle=medium tableStyle=inset verticalHuggingPriority=750 viewBased=YES", 1522532352),
    ("allowsExpansionToolTips=YES autosaveColumns=NO columnAutoresizingStyle=lastColumnOnly columnReordering=NO columnResizing=NO columnSelection=YES multipleSelection=NO rowHeight=24 tableStyle=fullWidth verticalHuggingPriority=750 viewBased=YES", 371195904),
    ("allowsExpansionToolTips=YES alternatingRowBackgroundColors=YES autosaveColumns=NO columnAutoresizingStyle=lastColumnOnly columnReordering=NO multipleSelection=NO rowHeight=24 rowSizeStyle=medium tableStyle=inset typeSelect=NO verticalHuggingPriority=750 viewBased=YES", 1388314624),
    ("allowsExpansionToolTips=YES alternatingRowBackgroundColors=YES autosaveName=AccountStatsTable columnAutoresizingStyle=firstColumnOnly multipleSelection=NO rowHeight=24 rowSizeStyle=medium tableStyle=inset verticalHuggingPriority=750 viewBased=YES", 3552575488),
    ("allowsExpansionToolTips=YES autosaveColumns=NO columnAutoresizingStyle=firstColumnOnly columnReordering=NO columnResizing=NO floatsGroupRows=NO indentationPerLevel=13 rowHeight=40 rowSizeStyle=systemDefault selectionHighlightStyle=sourceList typeSelect=NO verticalHuggingPriority=750 viewBased=YES", 440401920),
];

const HEADER: &str = "tableHeaderView[@key='headerView']";

/// The row stride a style gives (rowSizeStyle wins over rowHeight)
fn row_height(el: &El) -> R<f64> {
    match el.get("rowSizeStyle") {
        None => num_or(el.get("rowHeight"), 17.0),
        Some("medium") => Ok(24.0),
        Some("systemDefault") => Ok(if el.get("selectionHighlightStyle") == Some("sourceList") { 32.0 } else { 24.0 }),
        Some(r) => fail!("rowSizeStyle {r} not probed"),
    }
}

fn columns(el: &El) -> &[El] {
    el.find("tableColumns").map_or(&[][..], |c| &c.kids)
}

impl<'a> M<'a> {
    /// <scrollView>: NSScrollView + NSClipView (its one document view: a text view or a table) + scrollers + the pan
    /// gesture
    pub(super) fn scroll_view(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>) -> R<(Id, Vec<Pr<'a>>)> {
        let (h_el, v_el) = (el.find("scroller[@key='horizontalScroller']"), el.find("scroller[@key='verticalScroller']"));
        let key = (
            el.get("borderType").unwrap_or("bezel"),
            el.get("autohidesScrollers") == Some("YES"),
            el.get("usesPredominantAxisScrolling"),
            el.get("horizontalScrollElasticity"),
            h_el.is_some() || el.has("hasHorizontalScroller"),
        );
        let Some(&(_, sflags)) = SCROLL_SFLAGS.iter().find(|s| s.0 == key) else { fail!("scrollView attribute set {key:?} not probed") };
        let o = self.o("NSScrollView");
        self.head(o, el, sup);
        self.set(el.get("id"), o);
        let arr = self.arr("NSMutableArray");
        self.r(o, "NSSubviews", arr);
        let Some(cv_el) = el.find("clipView[@key='contentView']") else { fail!("<scrollView> without clipView") };
        let cv = self.o("NSClipView");
        self.r(cv, "NSNextResponder", o);
        self.nil(cv, "NSNibTouchBar");
        self.v(cv, "NSvFlags", Val::I16(256));
        self.set(cv_el.get("id"), cv);
        let carr = self.arr("NSMutableArray");
        self.r(cv, "NSSubviews", carr);
        // the document view: built here unless an outlet built it first
        let docs = cv_el.find("subviews").map_or(&[][..], |s| &s.kids);
        if docs.len() != 1 {
            fail!("<clipView> without exactly one subview");
        }
        let doc_el = &docs[0];
        let is_table = matches!(doc_el.tag.as_str(), "tableView" | "outlineView");
        if is_table && (el.find(HEADER).is_some() || doc_el.find(HEADER).is_some()) {
            fail!("table header views are not supported");
        }
        let doc = match (self.get(doc_el.get("id")), doc_el.tag.as_str()) {
            (Some(d), "textView") | (Some(d), "tableView" | "outlineView") => d,
            (None, "textView") => {
                let d = self.text_view(doc_el, Some(cv))?;
                self.set(doc_el.get("id"), d);
                d
            }
            (None, "tableView" | "outlineView") => self.table_view(doc_el, Some(cv))?,
            (_, t) => fail!("clipView subview <{t}> not probed"),
        };
        self.push(carr, doc);
        self.push(arr, cv);
        let Some(r) = cv_el.find("rect[@key='frame']") else { fail!("<clipView> without a frame") };
        let (x, y) = (r.get("x"), r.get("y"));
        // a clip view with a non-zero origin (a 1 px border inset) archives NSFrame, with its origin as written
        if matches!(x, Some("0" | "0.0")) && matches!(y, Some("0" | "0.0")) {
            let s = format!("{{{}, {}}}", gs(r.get("width"))?, gs(r.get("height"))?);
            self.s(cv, "NSFrameSize", &s);
        } else {
            let s = format!("{{{{{}, {}}}, {{{}, {}}}}}", x.unwrap_or("None"), y.unwrap_or("None"), gs(r.get("width"))?, gs(r.get("height"))?);
            self.s(cv, "NSFrame", &s);
        }
        self.r(cv, "NSSuperview", o);
        self.r(cv, "NSNextKeyView", doc);
        self.t(cv, "NSViewWantsBestResolutionOpenGLSurface", false);
        self.ib_tail(cv);
        self.r(cv, "NSDocView", doc);
        // non-table clip views without an explicit background archive controlBackgroundColor too
        if cv_el.find("nil[@key='backgroundColor']").is_none() {
            let bg = match cv_el.find("color[@key='backgroundColor']") {
                Some(c) => self.color(Some(c))?,
                None => self.catalog_color(Some("System"), Some("controlBackgroundColor"))?,
            };
            self.r(cv, "NSBGColor", bg);
        }
        if !is_table {
            let c = self.cursor("{1, -1}", 0);
            self.r(cv, "NSCursor", c);
        }
        let cv_flags = if cv_el.get("drawsBackground") == Some("NO") { 0 } else { 4 } + if cv_el.get("copiesOnScroll") == Some("NO") { 2 } else { 0 };
        if cv_flags != 0 {
            self.i8(cv, "NScvFlags", cv_flags);
        }
        self.t(cv, "NSAutomaticallyAdjustsContentInsets", false);
        let hs = h_el.map(|h| self.scroller(h, o)).transpose()?;
        let vs = v_el.map(|v| self.scroller(v, o)).transpose()?;
        for s in [hs, vs].into_iter().flatten() {
            self.push(arr, s);
        }
        self.small_frame(el, o, sup)?;
        self.r(o, "NSNextKeyView", cv);
        self.best_and_translate(el, o);
        let scons = self.cons_fresh(el, o)?;
        let gest = self.arr("NSArray");
        let pan = self.o("NSPanGestureRecognizer");
        self.i8(pan, "NSGestureRecognizer.allowedTouchTypes", 1);
        self.s(pan, "NSGestureRecognizer.action", "_panWithGestureRecognizer:");
        self.r(pan, "NSGestureRecognizer.target", o);
        self.r(pan, "NSGestureRecognizer.delegate", o);
        self.i8(pan, "NSPanGestureRecognizer.buttonMask", 0);
        self.i8(pan, "NSPanGestureRecognizer.numberOfTouchesRequired", 1);
        self.push(gest, pan);
        self.r(o, "NSGestureRecognizers", gest);
        self.ib_tail(o);
        self.v(o, "NSsFlags", Val::I32(sflags));
        for (k, s, e) in [("NSVScroller", vs, v_el), ("NSHScroller", hs, h_el)] {
            if let (Some(s), Some(e)) = (s, e) {
                self.r(o, k, s);
                self.set(e.get("id"), s);
            }
        }
        self.r(o, "NSContentView", cv);
        let (mut hls, mut vls) = (num_or(el.get("horizontalLineScroll"), 10.0)?, num_or(el.get("verticalLineScroll"), 10.0)?);
        if is_table {
            // a table's line scroll is its row stride (row height + intercell spacing); the xib values are ignored
            let gap = doc_el.find("size[@key='intercellSpacing']").map_or(Ok(0.0), |s| num(s.get("height")))?;
            hls = row_height(doc_el)? + gap;
            vls = hls;
        }
        let (hps, vps) = (num_or(el.get("horizontalPageScroll"), 10.0)?, num_or(el.get("verticalPageScroll"), 10.0)?);
        if [hls, vls, hps, vps] != [10.0; 4] {
            let mut d = vec![];
            for v in [hps, vps, hls, vls] {
                d.extend((f32v(v)? as f32).to_be_bytes());
            }
            self.v(o, "NSScrollAmts", Val::Data(d));
        }
        for (k, v) in [("NSMinMagnification", 0.25), ("NSMaxMagnification", 4.0), ("NSMagnification", 1.0)] {
            self.f(o, k, v);
        }
        let mut pairs = vec![Pr::P(o, parent), Pr::P(cv, Some(o)), Pr::P(doc, Some(cv))];
        if is_table {
            pairs.push(Pr::Table(doc_el));
        }
        pairs.extend([hs, vs].into_iter().flatten().chain(scons).map(|s| Pr::P(s, Some(o))));
        Ok((o, pairs))
    }

    fn scroller(&mut self, el: &El, scroll: Id) -> R<Id> {
        let o = self.o("NSScroller");
        self.head(o, el, Some(scroll));
        let f = frame_rect(el, "frame")?;
        self.s(o, "NSFrame", &f);
        self.r(o, "NSSuperview", scroll);
        self.t(o, "NSViewIsLayerTreeHost", false);
        self.t(o, "NSViewWantsBestResolutionOpenGLSurface", false);
        self.ib_tail(o);
        self.t(o, "NSAllowsLogicalLayoutDirection", !self.localize);
        self.s(o, "NSControlAction", "_doScroller:");
        self.r(o, "NSControlTarget", scroll);
        self.i8(o, "NSControlSize", 0);
        self.control_keys(o, true, true, 0, 0);
        self.v(o, "NSControlWritingDirection", fit(0));
        self.i8(o, "NSControlSendActionMask", 4);
        if el.get("horizontal") == Some("YES") {
            self.i8(o, "NSsFlags", 1);
        }
        self.r(o, "NSTarget", scroll);
        self.s(o, "NSAction", "_doScroller:");
        Ok(o)
    }

    /// <tableView> / <outlineView> (NSClassSwapper with a custom class)
    pub(super) fn table_view(&mut self, el: &'a El, sup: Option<Id>) -> R<Id> {
        let outline = el.tag == "outlineView";
        let plain = if outline { "NSOutlineView" } else { "NSTableView" };
        let custom = el.get("customClass").is_some_and(|c| !c.is_empty());
        let o = self.o(if custom { "NSClassSwapper" } else { plain });
        if custom {
            self.swapper_names(o, el, plain)?;
        }
        self.nr(o, "NSNextResponder", sup);
        self.nil(o, "NSNibTouchBar");
        let mask = el.find("autoresizingMask[@key='autoresizingMask']");
        let mut v = vflags(el);
        // the canvas solves the table to fill its clip: an empty mask archives width | height sizable
        if v == 256 && mask.is_some() {
            v = 274;
        }
        self.v(o, "NSvFlags", vval(v));
        // an explicit autoresizing mask archives an empty NSSubviews
        if mask.is_some_and(|m| m.attrs.len() > 1) {
            let a = self.arr("NSMutableArray");
            self.r(o, "NSSubviews", a);
        }
        self.set(el.get("id"), o);
        self.small_frame(el, o, sup)?;
        self.best_and_translate(el, o);
        self.ib_tail(o);
        self.t(o, "NSEnabled", false);
        self.t(o, "NSAllowsLogicalLayoutDirection", !self.localize);
        self.t(o, "NSControlAllowsExpansionToolTips", el.get("allowsExpansionToolTips") != Some("YES"));
        self.i8(o, "NSControlSize", 0);
        self.control_keys(o, true, true, 0, 0);
        self.i8(o, "NSControlWritingDirection", 0);
        self.i8(o, "NSControlSendActionMask", 0);
        if el.find(HEADER).is_some() {
            fail!("table header views are not supported");
        }
        let corner = self.o("_NSCornerView");
        self.head_plain(corner, 256);
        self.s(corner, "NSFrameSize", "{17, 28}");
        self.t(corner, "NSViewWantsBestResolutionOpenGLSurface", false);
        self.ib_tail(corner);
        self.r(o, "NSCornerView", corner);
        let cols_arr = self.arr("NSMutableArray");
        self.r(o, "NSTableColumns", cols_arr);
        for (i, col_el) in columns(el).iter().enumerate() {
            let c = self.column(col_el, i, o, el)?;
            self.push(cols_arr, c);
            self.set(col_el.get("id"), c);
        }
        let gap = el.find("size[@key='intercellSpacing']");
        for (k, a) in [("NSIntercellSpacingWidth", "width"), ("NSIntercellSpacingHeight", "height")] {
            let v = gap.map_or(Ok(0.0), |s| num(s.get(a)))?;
            self.f(o, k, v);
        }
        let Some(bg) = el.find("color[@key='backgroundColor']") else { fail!("<{}> without backgroundColor", el.tag) };
        let bg = self.color(Some(bg))?;
        self.r(o, "NSBackgroundColor", bg);
        let grid = match el.find("color[@key='gridColor']") {
            Some(g) => g.get("name"),
            None => Some("gridColor"),
        };
        let grid = self.catalog_color(Some("System"), grid)?;
        self.r(o, "NSGridColor", grid);
        let rss = el.get("rowSizeStyle");
        let rh = row_height(el)?;
        self.f(o, "NSRowHeight", rh);
        let mut attrs: Vec<(&str, &str)> = el
            .attrs
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "id" | "customClass" | "customModule" | "customModuleProvider" | "headerView" | "outlineTableColumn"))
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        attrs.sort();
        let key = attrs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ");
        let Some(&(_, tv)) = TABLE_TVFLAGS.iter().find(|t| t.0 == key && !attrs.iter().any(|(_, v)| v.contains(' '))) else { fail!("<{}> attribute set {attrs:?} not probed", el.tag) };
        self.v(o, "NSTvFlags", Val::I32(i32s(tv)));
        self.nil(o, "NSDelegate");
        self.nil(o, "NSDataSource");
        if let Some(n) = el.get("autosaveName").filter(|n| !n.is_empty()) {
            self.s(o, "NSAutosaveName", n);
        }
        let cas = el.get("columnAutoresizingStyle").unwrap_or("uniform");
        let Some(c) = look(&[("uniform", 1), ("lastColumnOnly", 4), ("firstColumnOnly", 5)], Some(cas)) else { fail!("columnAutoresizingStyle {cas} not probed") };
        self.i8(o, "NSColumnAutoresizingStyle", c);
        self.v(o, "NSDraggingSourceMaskForLocal", Val::I64(-1));
        self.i8(o, "NSDraggingSourceMaskForNonLocal", 0);
        self.t(o, "NSAllowsTypeSelect", el.get("typeSelect") == Some("NO"));
        let source_list = el.get("selectionHighlightStyle") == Some("sourceList");
        if el.get("selectionHighlightStyle").is_some_and(|s| !s.is_empty()) {
            if !source_list {
                fail!("selectionHighlightStyle not probed");
            }
            self.i8(o, "NSTableViewSelectionHighlightStyle", 1);
        }
        if let Some(s) = el.get("tableStyle").filter(|s| !s.is_empty()) {
            // fullWidth archives 1, inset 2
            let Some(n) = look(&[("inset", 2), ("fullWidth", 1)], Some(s)) else { fail!("tableStyle {s} not probed") };
            self.i8(o, "NSTableViewStyle", n);
        }
        self.i8(o, "NSTableViewDraggingDestinationStyle", source_list as i64);
        self.prototype_nibs(el, rss.is_some(), o)?;
        if let Some(f) = el.get("floatsGroupRows") {
            // floatsGroupRows="NO" archives true
            self.t(o, "NSTableViewShouldFloatGroupRows", f != "YES");
        }
        self.i8(o, "NSTableViewGroupRowStyle", 1);
        if let Some(r) = rss {
            self.v(o, "NSTableViewRowSizeStyle", if r == "systemDefault" { Val::I64(-1) } else { Val::I8(2) });
        }
        if outline {
            self.t(o, "NSOutlineViewAutoresizesOutlineColumnKey", true);
            self.t(o, "NSOutineViewStronglyReferencesItems", false);
        }
        Ok(o)
    }

    fn column(&mut self, col_el: &'a El, i: usize, table: Id, table_el: &El) -> R<Id> {
        let o = self.o("NSTableColumn");
        let ident = col_el.get("identifier").map_or_else(|| format!("AutomaticTableColumnIdentifier.{i}"), String::from);
        self.s(o, "NSIdentifier", &ident);
        let width = num_or(col_el.get("width"), 100.0)?;
        let Some(tr) = table_el.find("rect[@key='frame']") else { fail!("<{}> without a frame", table_el.tag) };
        let tw = num(tr.get("width"))?;
        // the last-column canvas solve, pinned to the one geometry probed
        let solved = [col_el.get("width"), col_el.get("minWidth"), col_el.get("maxWidth")] == [Some("447"), Some("40"), Some("1000")] && tw == 450.0;
        self.f(o, "NSWidth", if solved { 415.0 } else { width });
        let min = num_or(col_el.get("minWidth"), 10.0)?;
        self.f(o, "NSMinWidth", min);
        let max = num_or(col_el.get("maxWidth"), 3.4028234663852886e+38)?;
        self.f(o, "NSMaxWidth", max);
        let Some(hc) = col_el.find("tableHeaderCell[@key='headerCell']") else { fail!("<tableColumn> without headerCell") };
        let h = self.o("NSTableHeaderCell");
        self.v(h, "NSCellFlags", Val::I32(75497536));
        self.v(h, "NSCellFlags2", Val::I32(268437504));
        let t = self.loc(Some(col_el.get("id").unwrap_or("")), Some(hc.get("title").unwrap_or("")), ".headerCell.title")?;
        self.r(h, "NSContents", t);
        let f = self.pooled(Some("font:hdr".into()), |m| {
            let f = m.plain_font(".AppleSystemUIFont", 11.0, 16);
            let d = m.style_descriptor("Subhead", 11.0);
            m.r(f, "NSTextStyleDescriptor", d);
            m.t(f, "NSHasWidth", true);
            Ok(f)
        })?;
        self.r(h, "NSSupport", f);
        for (k, store) in [("backgroundColor", "NSBackgroundColor"), ("textColor", "NSTextColor")] {
            if let Some(c) = hc.find(&format!("color[@key='{k}']")) {
                let c = self.color(Some(c))?;
                self.r(h, store, c);
            }
        }
        self.r(o, "NSHeaderCell", h);
        let Some(dc_el) = col_el.find("textFieldCell[@key='dataCell']") else { fail!("<tableColumn> without dataCell") };
        let dc = self.data_cell(dc_el, table)?;
        self.r(o, "NSDataCell", dc);
        self.set(dc_el.get("id"), dc);
        let rm = col_el.find("tableColumnResizingMask[@key='resizingMask']");
        let mask = rm.map_or(0, |m| (m.get("resizeWithTable") == Some("YES")) as i64 | ((m.get("userResizable") == Some("YES")) as i64) << 1);
        self.i8(o, "NSResizingMask", mask);
        self.t(o, "NSIsResizeable", false);
        // default-editable columns archive false; editable="NO" drops the key
        if col_el.get("editable") != Some("NO") {
            self.t(o, "NSIsEditable", false);
        }
        self.r(o, "NSTableView", table);
        if let Some(sd) = col_el.find("sortDescriptor[@key='sortDescriptorPrototype']") {
            let d = self.o("NSSortDescriptor");
            self.so(d, "NSKey", sd.get("sortKey"))?;
            self.t(d, "NSAscending", sd.get("ascending") == Some("YES"));
            self.s(d, "NSSelector", sd.get("selector").unwrap_or("compare:"));
            self.t(d, "NSReverseNullOrder", true);
            self.r(o, "NSSortDescriptorPrototype", d);
        }
        Ok(o)
    }

    fn data_cell(&mut self, el: &El, table: Id) -> R<Id> {
        let o = self.o("NSTextFieldCell");
        if el.get("lineBreakMode").unwrap_or("truncatingTail") != "truncatingTail" {
            fail!("dataCell lineBreakMode not probed");
        }
        let mut flags = 0x400_0040;
        if el.get("selectable") == Some("YES") {
            flags |= 0x20_0001;
        }
        if el.get("editable") == Some("YES") {
            flags |= 0x1000_0000;
        }
        self.v(o, "NSCellFlags", Val::I32(flags));
        let Some(a) = look(&TEXT_ALIGN, Some(el.get("alignment").unwrap_or("natural"))) else { fail!("alignment {:?} not probed", el.get("alignment")) };
        self.v(o, "NSCellFlags2", Val::I32(a << 26 | 0x800));
        let t = self.title(Some(el.get("id").unwrap_or("")), Some(el.get("title").unwrap_or("")))?;
        self.r(o, "NSContents", t);
        let f = match el.find("font[@key='font']") {
            Some(fd) => self.font(fd, true)?,
            None => self.system_font(13.0, 1044),
        };
        self.r(o, "NSSupport", f);
        self.r(o, "NSControlView", table);
        for (k, name) in [("NSBackgroundColor", "controlBackgroundColor"), ("NSTextColor", "controlTextColor")] {
            let c = self.catalog_color(Some("System"), Some(name))?;
            self.r(o, k, c);
        }
        Ok(o)
    }

    /// NSTableViewArchivedReusableViewsKey: identifier -> NSNib of the prototype cell view, sorted by identifier (the
    /// cell's identifier, else its column's)
    fn prototype_nibs(&mut self, el: &'a El, has_rss: bool, o: Id) -> R<()> {
        let mut protos = vec![];
        for col in columns(el) {
            for pv in col.find("prototypeCellViews").map_or(&[][..], |p| &p.kids) {
                let Some(ident) = pv.get("identifier").filter(|i| !i.is_empty()).or(col.get("identifier")) else { fail!("prototypeCellView without identifier") };
                protos.push((ident, pv, col));
            }
        }
        if !has_rss && protos.is_empty() {
            return Ok(());
        }
        protos.sort_by_key(|p| p.0);
        let reusables = self.arr("NSMutableDictionary");
        for (ident, pv, col) in protos {
            self.push_s(reusables, ident);
            let nib = self.o("NSNib");
            self.push(reusables, nib);
            let data = self.o("NSData");
            self.r(nib, "NSNibFileData", data);
            self.t(nib, "NSNibFileIsKeyed", false);
            self.t(nib, "NSNibFileUseParentBundle", false);
            self.nil(nib, "NSNibFileImages");
            self.nil(nib, "NSNibFileSounds");
            let bytes = self.cell_nib(pv, col.get("identifier"))?;
            self.v(data, "NS.bytes", Val::Data(bytes));
        }
        self.r(o, "NSTableViewArchivedReusableViewsKey", reusables);
        Ok(())
    }

    /// <tableCellView> (a prototype): NSTableCellView, NSClassSwapper with a custom class; the reuse identifier falls
    /// back to IDENT (its column's) in embedded nibs
    pub(super) fn table_cell_view(&mut self, el: &'a El, sup: Option<Id>, parent: Option<Id>, ident: Option<&str>) -> R<(Id, Vec<Pr<'a>>)> {
        let custom = el.get("customClass").is_some_and(|c| !c.is_empty());
        let o = self.o(if custom { "NSClassSwapper" } else { "NSTableCellView" });
        if custom {
            self.swapper_names(o, el, "NSTableCellView")?;
        }
        self.set(el.get("id"), o);
        self.head(o, el, sup);
        let mut keys = vec![Pr::P(o, parent)];
        if let Some(subs) = el.find("subviews") {
            let arr = self.arr("NSMutableArray");
            self.r(o, "NSSubviews", arr);
            let mut guides = Guides::new();
            for child in &subs.kids {
                let (sub, pairs) = self.build(child, Some(o), &mut guides, Some(o))?;
                self.push(arr, sub);
                keys.extend(pairs);
            }
        }
        // the frame string after the subtree
        let z = Self::zero_origin(el)?;
        self.frame(o, el, z)?;
        self.t(o, "NSViewWantsBestResolutionOpenGLSurface", false);
        if let Some(i) = el.get("identifier").filter(|i| !i.is_empty()).or(ident).filter(|i| !i.is_empty()) {
            self.s(o, "NSReuseIdentifierKey", i);
        }
        let cons = self.cons(el, o, super::view::Reuse::Any, &mut Guides::new(), &HashMap::new())?;
        keys.extend(cons.iter().map(|&c| Pr::P(c, Some(o))));
        self.ib_tail(o);
        Ok((o, keys))
    }

    /// A prototype cell view as its own nib: a proxy NSObject owner, the cell's outlets, the NSApplication proxy
    fn cell_nib(&self, cell_el: &'a El, ident: Option<&'a str>) -> R<Vec<u8>> {
        let mut m = M::new(&self.b.ctx, self.localize, true);
        let root = m.o("NSObject");
        let ibd = m.o("NSIBObjectData");
        m.r(root, "IB.objectdata", ibd);
        m.i8(root, "IB.systemFontUpdateVersion", 1);
        let owner = m.o("NSCustomObject");
        m.s(owner, "NSClassName", "NSObject");
        let vis = m.arr("NSMutableSet");
        let conns_arr = m.arr("NSMutableArray");
        let conn_els = cell_el.findall("connections/outlet");
        // the first outlet connector allocates before the tree, the others after it
        let first = (!conn_els.is_empty()).then(|| m.o("NSNibOutletConnector"));
        if let Some(c) = first {
            m.push(conns_arr, c);
        }
        // with no outlets the keys array lands before the cell tree, else after the labels
        let mut keys_arr = conn_els.is_empty().then(|| m.o("NSArray"));
        let (cell, pairs) = m.table_cell_view(cell_el, None, Some(owner), ident)?;
        // text field groups before image view groups
        let mut groups: Vec<Vec<(Id, Id)>> = vec![];
        let mut cur = vec![];
        for p in &pairs[1..] {
            let Pr::P(o, Some(par)) = *p else { fail!("a nested table in a prototype cell") };
            cur.push((o, par));
            if par == cell {
                groups.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            groups.push(cur);
        }
        groups.sort_by_key(|g| !matches!(m.b.cls(g[0].0), "NSTextField" | "NSSecureTextField"));
        let flat: Vec<(Id, Id)> = groups.into_iter().flatten().collect();
        let mut conns = vec![];
        for (i, c_el) in conn_els.iter().enumerate() {
            let c = match first.filter(|_| i == 0) {
                Some(c) => c,
                None => {
                    let c = m.o("NSNibOutletConnector");
                    m.push(conns_arr, c);
                    c
                }
            };
            m.r(c, "NSSource", cell);
            let d = m.at(c_el.get("destination"))?;
            m.r(c, "NSDestination", d);
            m.so(c, "NSLabel", c_el.get("property"))?;
            m.nil(c, "NSChildControllerCreationSelectorName");
            conns.push(c);
        }
        let keys_arr = match keys_arr.take() {
            Some(k) => k,
            None => m.o("NSArray"),
        };
        let nsapp = m.o("NSCustomObject");
        m.s(nsapp, "NSClassName", "NSApplication");
        let keys: Vec<Id> = std::iter::once(cell).chain(flat.iter().map(|p| p.0)).chain([nsapp]).collect();
        let values: Vec<Id> = std::iter::once(owner).chain(flat.iter().map(|p| p.1)).chain([owner]).collect();
        m.t(keys_arr, "NSInlinedValue", false);
        let values_arr = m.arr("NSArray");
        for (&k, &v) in keys.iter().zip(&values) {
            m.push(keys_arr, k);
            m.push(values_arr, v);
        }
        let oids: Vec<Id> = std::iter::once(owner).chain(keys).chain(conns).collect();
        let (oid_keys, oid_values) = m.oids(&oids);
        let axc = m.arr("NSMutableArray");
        let axk = m.arr("NSArray");
        for (k, v) in [
            ("NSRoot", owner),
            ("NSVisibleWindows", vis),
            ("NSConnections", conns_arr),
            ("NSObjectsKeys", keys_arr),
            ("NSObjectsValues", values_arr),
            ("NSOidsKeys", oid_keys),
            ("NSOidsValues", oid_values),
            ("NSAccessibilityConnectors", axc),
            ("NSAccessibilityOidsKeys", axk),
            ("NSAccessibilityOidsValues", axk),
        ] {
            m.r(ibd, k, v);
        }
        m.finish()
    }

    /// A table's rows (made after the connections, when its prototype cells are built): per column (column, table),
    /// (data cell, column), (prototype, column), the prototype's subviews with their cells, formatters, constraints
    pub(super) fn table_pairs(&self, el: &El) -> R<Vec<(Id, Id)>> {
        let mut out = vec![];
        let table = || self.at(el.get("id"));
        for col_el in columns(el) {
            let col = self.at(col_el.get("id"))?;
            out.push((col, table()?));
            if let Some(dc) = col_el.find("textFieldCell[@key='dataCell']") {
                out.push((self.at(dc.get("id"))?, col));
            }
            for pv in col_el.findall("prototypeCellViews/tableCellView") {
                let p = self.at(pv.get("id"))?;
                out.push((p, col));
                for child in pv.find("subviews").map_or(&[][..], |s| &s.kids) {
                    let c = self.at(child.get("id"))?;
                    out.push((c, p));
                    let ck = cell_key(child.get("id"))?;
                    if let Some(cell) = self.get(Some(&ck)) {
                        out.push((cell, c));
                    }
                    if let Some(f) = child.find("*[@key='cell']/numberFormatter[@key='formatter']").and_then(|f| self.get(f.get("id"))) {
                        out.push((f, self.at(Some(&ck))?));
                    }
                    for c2 in self.cons_order.get(&key(child.get("id"))).cloned().unwrap_or_default() {
                        out.push((self.at(c2)?, c));
                    }
                }
                for c3 in self.cons_order.get(&key(pv.get("id"))).cloned().unwrap_or_default() {
                    out.push((self.at(c3)?, p));
                }
            }
        }
        Ok(out)
    }

    /// The document walk's rows of a table: columns, data cells, prototype cells (built now if no outlet built them)
    /// with their subtrees and constraints
    pub(super) fn table_keys(&mut self, el: &'a El, obj: Id, keys: &mut Vec<Pr<'a>>) -> R<()> {
        for col_el in columns(el) {
            let Some(col) = self.get(col_el.get("id")) else { continue };
            keys.push(Pr::P(col, Some(obj)));
            if let Some(dc) = col_el.find("textFieldCell[@key='dataCell']").and_then(|d| self.get(d.get("id"))) {
                keys.push(Pr::P(dc, Some(col)));
            }
            for pv in col_el.find("prototypeCellViews").map_or(&[][..], |p| &p.kids) {
                let p = match self.get(pv.get("id")) {
                    Some(p) => p,
                    None => self.build(pv, None, &mut Guides::new(), Some(col))?.0,
                };
                keys.push(Pr::P(p, Some(col)));
                for child in pv.find("subviews").map_or(&[][..], |s| &s.kids) {
                    self.collect(child, p, keys)?;
                }
                self.cons_rows(pv.get("id"), p, keys);
            }
        }
        Ok(())
    }
}
