//! xcodebuild -resultStreamPath: the result stream Xcode 27.2 writes while it tests, one StreamedEvent per line, in the
//! typed JSON xcresulttool prints (every value {"_type": {"_name": ...}, "_value": ...}, keys sorted, "/" as "\/"):
//! the invocation and its action starting, the action log's sections as Xcode opens them (created, attached, their
//! messages, their text, closed with their tail), the tests starting and finishing, their issues, then the ends.
//! Written from what went into the result bundle (the writer's objects), in the order Xcode emits them: a section's
//! text goes to the section and each one around it up to the test process's (a test case's also to the action's top
//! section, right after its own).
use super::bundle::{o, vd, vi, vs, Obj, Val};
use super::writer::Writer;
use anyhow::Result;
use regex_lite::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::LazyLock;

/// a suite whose tests each took less than this: Xcode gets their events in one go
const FAST_TEST: f64 = 0.0012;
const PAYLOAD: &str = "AnyStreamedEventPayload";
const HEAD_KEYS: [&str; 10] = ["commandDetails", "domainType", "location", "runnablePath", "runnableUTI", "startTime", "subtitle", "suiteName", "testName", "title"];
const TAIL_KEYS: [&str; 6] = ["duration", "exitCode", "result", "summary", "testsPassedString", "wasSkipped"];
static ERROR_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r":\d+: error: ").unwrap());
static PID_SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" \(\d+\)$").unwrap());

fn supers(name: &str) -> &'static [&'static str] {
    if name == "ActionTestSummaryIdentifiableObject" {
        return &["ActionAbstractTestSummary"];
    }
    super::bundle::supers(name)
}

fn typ(name: &str, chain: &[&str]) -> Value {
    let mut t = json!({"_name": name});
    if let Some((first, rest)) = chain.split_first() {
        t["_supertype"] = typ(first, rest);
    }
    t
}

fn typedef(name: &str, chain: &[&str]) -> Val {
    o! { "TypeDefinition", name = vs(name), supertype = chain.split_first().map(|(f, r)| typedef(f, r)) }
}

/// A value in the stream's typed JSON; sup: the object's supertype chain when not its type's own
fn js(x: &Val, sup: Option<&[&str]>) -> Value {
    match x {
        Val::Arr(v) => {
            let mut m = json!({"_type": {"_name": "Array"}});
            if !v.is_empty() {
                m["_values"] = Value::Array(v.iter().map(|e| js(e, None)).collect());
            }
            m
        }
        Val::Leaf(t, v) => json!({"_type": {"_name": t}, "_value": v}),
        Val::Ref(id, target) => js(&o! { "Reference", id = vs(id), targetType = target.map(|t| typedef(t, supers(t))) }, None),
        Val::Obj(o) => {
            let mut m = Map::new();
            m.insert("_type".into(), typ(o.t, sup.unwrap_or_else(|| supers(o.t))));
            for (k, v) in &o.f {
                m.insert((*k).into(), js(v, None));
            }
            Value::Object(m)
        }
    }
}

/// One event line (NSJSONSerialization: keys sorted, no spaces, "/" escaped, the rest as UTF-8)
fn line(name: &str, payload: &'static str, fields: Vec<(&'static str, Val)>, sup: &[(&'static str, &[&str])]) -> String {
    let mut p = Map::new();
    p.insert("_type".into(), typ(payload, &[PAYLOAD]));
    for (k, v) in &fields {
        let own = sup.iter().find(|(n, _)| n == k).map(|x| x.1);
        p.insert((*k).into(), js(v, own));
    }
    let ev = json!({"_type": {"_name": "StreamedEvent"}, "name": js(&vs(name), None), "structuredPayload": Value::Object(p)});
    serde_json::to_string(&ev).unwrap_or_default().replace('/', "\\/")
}

/// a section's head or tail: its fields of that part, typed <Section>Head / <Section>Tail, and its supertype
fn part(o: &Obj, keys: &[&str], kind: &str) -> (Val, Vec<&'static str>) {
    let mut f: Vec<(&'static str, Val)> = o.f.iter().filter(|(k, _)| keys.contains(k)).cloned().collect();
    if kind == "Tail" && o.t == "ActivityLogCommandInvocationSection" && !f.iter().any(|(k, _)| *k == "exitCode") {
        f.push(("exitCode", vi(0)));
    }
    let name = match (o.t, kind) {
        ("ActivityLogUnitTestSection", "Head") => "ActivityLogUnitTestSectionHead",
        ("ActivityLogUnitTestSection", _) => "ActivityLogUnitTestSectionTail",
        ("ActivityLogCommandInvocationSection", "Head") => "ActivityLogCommandInvocationSectionHead",
        ("ActivityLogCommandInvocationSection", _) => "ActivityLogCommandInvocationSectionTail",
        ("ActivityLogMajorSection", "Head") => "ActivityLogMajorSectionHead",
        ("ActivityLogMajorSection", _) => "ActivityLogMajorSectionTail",
        (_, "Head") => "ActivityLogSectionHead",
        _ => "ActivityLogSectionTail",
    };
    let sup: Vec<&'static str> = if o.t == "ActivityLogSection" { vec![] } else { vec![if kind == "Head" { "ActivityLogSectionHead" } else { "ActivityLogSectionTail" }] };
    (Val::Obj(Obj { t: name, f }), sup)
}

fn text(o: &Obj, k: &str) -> String {
    o.text(k).unwrap_or("").to_string()
}

fn suite_child_path(parent_path: &[String], o: &Obj) -> Vec<String> {
    let name = text(o, "suiteName");
    if matches!(name.as_str(), "All tests" | "Selected tests") || name.ends_with(".xctest") {
        Vec::new()
    } else {
        let mut p = parent_path.to_vec();
        if !name.is_empty() {
            p.push(name);
        }
        p
    }
}

/// A test case's output as Xcode receives it: its "started" line, each failure's line on its own, the rest together
fn chunks(out: &str) -> Vec<(bool, String)> {
    let ls = super::actionlog::lines_keep(out);
    let Some((first, rest)) = ls.split_first() else { return vec![] };
    let mut res = vec![(false, first.to_string())];
    let mut pending = String::new();
    for ln in rest {
        if ERROR_LINE.is_match(ln) {
            if !pending.is_empty() {
                res.push((false, std::mem::take(&mut pending)));
            }
            res.push((true, ln.to_string()));
        } else {
            pending += ln;
        }
    }
    if !pending.is_empty() {
        res.push((false, pending));
    }
    res
}

enum Queued {
    Finished(Option<Val>),
    Emitted(Vec<Val>),
}

/// The launch sections a target's first worker opened: closed before its suites end, once
#[derive(Default)]
struct Launch {
    open: Vec<(Obj, usize)>,
    done: bool,
}

struct Stream {
    out: Vec<String>,
    n: usize,
    info: Val,
    target: String,
    tests: HashMap<(String, String), VecDeque<Val>>,
    groups: HashMap<(String, String), VecDeque<Val>>,
    announced: HashMap<String, Val>,
    started_early: HashSet<String>,
    after_start: Vec<Queued>,
    after_finish: Vec<Queued>,
    batched: Vec<Queued>,
    /// the test failures by test case ("Class.test()"), as the action's issues list them
    issues: HashMap<String, Vec<Val>>,
}

impl Stream {
    fn ev(&mut self, name: &str, payload: &'static str, fields: Vec<(&'static str, Val)>) {
        self.out.push(line(name, payload, fields, &[]));
    }

    fn advisory(&mut self, progress: Option<f64>) {
        let mut f = vec![("message", vs("Testing…"))];
        f.extend(progress.map(|p| ("progress", vd(p))));
        self.ev("advisoryMessage", "AdvisoryMessageEventPayload", f);
    }

    fn created(&mut self, o: &Obj, parent: usize, head: Option<&Obj>) -> usize {
        self.n += 1;
        let idx = self.n;
        let (hd, sup) = part(head.unwrap_or(o), &HEAD_KEYS, "Head");
        self.out.push(line("logSectionCreated", "LogSectionCreatedEventPayload", vec![("head", hd), ("resultInfo", self.info.clone()), ("sectionIndex", vi(idx as i64))], &[("head", &sup)]));
        self.ev("logSectionAttached", "LogSectionAttachedEventPayload", vec![("childSectionIndex", vi(idx as i64)), ("parentSectionIndex", vi(parent as i64)), ("resultInfo", self.info.clone())]);
        idx
    }

    fn messages(&mut self, msgs: &[&Obj], idx: usize) {
        for m in msgs {
            self.ev("logMessageEmitted", "LogMessageEmittedEventPayload", vec![("message", Val::Obj((*m).clone())), ("resultInfo", self.info.clone()), ("sectionIndex", vi(idx as i64))]);
        }
    }

    fn closed(&mut self, o: &Obj, idx: usize) {
        let (tl, sup) = part(o, &TAIL_KEYS, "Tail");
        self.out.push(line("logSectionClosed", "LogSectionClosedEventPayload", vec![("resultInfo", self.info.clone()), ("sectionIndex", vi(idx as i64)), ("tail", tl)], &[("tail", &sup)]));
    }

    /// txt appended to section idx and each of chain; a test case's also to the action's top section after its own
    fn text(&mut self, idx: usize, chain: &[usize], txt: &str, case_top: bool) {
        if txt.is_empty() {
            return;
        }
        let mut to = vec![idx];
        if case_top {
            to.push(1);
        }
        to.extend_from_slice(chain);
        for k in to {
            self.ev("logTextAppended", "LogTextAppendedEventPayload", vec![("resultInfo", self.info.clone()), ("sectionIndex", vi(k as i64)), ("text", vs(txt))]);
        }
    }

    fn has_test(&self, ident: &str) -> bool {
        self.tests.contains_key(&(self.target.clone(), ident.to_string()))
    }

    fn take_test(&mut self, ident: &str) -> Option<Val> {
        let q = self.tests.get_mut(&(self.target.clone(), ident.to_string()))?;
        if q.len() > 1 {
            q.pop_front()
        } else {
            q.front().cloned()
        }
    }

    fn take_group(&mut self, ident: &str) -> Option<Val> {
        let q = self.groups.get_mut(&(self.target.clone(), ident.to_string()))?;
        if q.len() > 1 {
            q.pop_front()
        } else {
            q.front().cloned()
        }
    }

    fn suite_started(&mut self, o: &Obj, own_path: &[String], starts: bool) -> Option<Val> {
        let name = text(o, "suiteName");
        let key = if own_path.is_empty() { name.clone() } else { own_path.join("/") };
        if let Some(g) = self.announced.get(&key) {
            return Some(g.clone());
        }
        let g = self.take_group(&key).or_else(|| (key != name).then(|| self.take_group(&name)).flatten())?;
        self.announced.insert(key, g.clone());
        // (its summary as testSuiteStarted says it: no subtests, no time yet)
        let mut sg = g.clone();
        sg.obj_mut().set("duration", vd(0.0));
        sg.obj_mut().set("subtests", Val::Arr(vec![]));
        self.ev("testSuiteStarted", "TestEventPayload", vec![("resultInfo", self.info.clone()), ("testIdentifier", sg)]);
        if starts {
            self.early_starts(o, own_path);
        }
        Some(g)
    }

    /// a class's suite whose tests all ran in under FAST_TEST each
    fn fast(o: &Obj) -> bool {
        let kids = o.objs("subsections");
        !kids.is_empty() && kids.iter().all(|k| k.get("testName").is_some() && k.text("duration").and_then(|x| x.parse::<f64>().ok()).is_some_and(|x| x < FAST_TEST))
    }

    fn resolve_case_keys(&self, path: &[String], raw_test: &str) -> (String, String, String) {
        let raw_ident = if path.is_empty() { raw_test.to_string() } else { format!("{}/{raw_test}", path.join("/")) };
        let raw_symbol = if path.is_empty() { raw_test.to_string() } else { format!("{}.{raw_test}", path.join(".")) };
        if self.has_test(&raw_ident) || self.issues.contains_key(&raw_symbol) {
            return (raw_ident, raw_test.to_string(), raw_symbol);
        }
        if let Some(bare) = raw_test.strip_suffix("()") {
            let alt_ident = if path.is_empty() { bare.to_string() } else { format!("{}/{bare}", path.join("/")) };
            let alt_symbol = if path.is_empty() { bare.to_string() } else { format!("{}.{bare}", path.join(".")) };
            if self.has_test(&alt_ident) || self.issues.contains_key(&alt_symbol) {
                return (alt_ident, bare.to_string(), alt_symbol);
            }
        }
        (raw_ident, raw_test.to_string(), raw_symbol)
    }

    /// a fast suite's tests' starts, all at once
    fn early_starts(&mut self, o: &Obj, own_path: &[String]) {
        if !Self::fast(o) {
            return;
        }
        for k in o.objs("subsections") {
            let raw_tn = text(k, "testName");
            let (ident, tn, _) = self.resolve_case_keys(own_path, &raw_tn);
            if self.started_early.insert(ident.clone()) {
                self.test_started(&ident, &tn);
            }
        }
    }

    fn test_started(&mut self, ident: &str, test: &str) {
        self.ev("testStarted", "TestEventPayload", vec![("resultInfo", self.info.clone()), ("testIdentifier", o! { "ActionTestSummaryIdentifiableObject", identifier = vs(ident), name = vs(test) })]);
    }

    fn flush(&mut self, which: u8) {
        let q = std::mem::take(match which {
            0 => &mut self.after_start,
            1 => &mut self.after_finish,
            _ => &mut self.batched,
        });
        for x in q {
            match x {
                Queued::Finished(Some(meta)) => self.ev("testFinished", "TestFinishedEventPayload", vec![("resultInfo", self.info.clone()), ("test", meta)]),
                Queued::Finished(None) => {}
                Queued::Emitted(issues) => {
                    for iss in issues {
                        self.ev("issueEmitted", "IssueEmittedEventPayload", vec![("issue", iss), ("resultInfo", self.info.clone()), ("severity", vs("testFailure"))]);
                    }
                }
            }
        }
    }

    fn close_launch(&mut self, l: &mut Launch) {
        for (o, i) in std::mem::take(&mut l.open) {
            self.closed(&o, i);
        }
        l.done = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn suite<'o>(
        &mut self,
        o: &'o Obj,
        parent: usize,
        chain: &[usize],
        parent_path: &[String],
        pending: &mut Vec<Val>,
        launch: Option<&mut Launch>,
        next_suite: Option<(&'o Obj, Vec<String>)>,
    ) {
        let own_path = suite_child_path(parent_path, o);
        let g = self.suite_started(o, &own_path, true);
        let idx = self.created(o, parent, None);
        let out = text(o, "emittedOutput");
        let kids = o.objs("subsections");
        let outs: Vec<String> = kids.iter().map(|k| text(k, "emittedOutput")).filter(|x| !x.is_empty()).collect();
        let (first, last) = (outs.first().cloned().unwrap_or_default(), outs.last().cloned().unwrap_or_default());
        let head_end = if first.is_empty() { None } else { out.find(&first) };
        let head = match head_end {
            Some(h) if h > 0 => out[..h].to_string(),
            _ if kids.is_empty() => out.clone(),
            _ => out.split_inclusive('\n').next().unwrap_or("").to_string(),
        };
        let tail_start = if last.is_empty() { out.len() } else { out.rfind(&last).map_or(out.len(), |k| k + last.len()) };
        let tail = if kids.is_empty() { String::new() } else { out[tail_start..].to_string() };
        self.text(idx, chain, &head, false);
        self.messages(&o.objs("messages"), idx);
        // (Xcode 27.2: the suites a suite starts with are announced together, right after its own first line)
        let mut k0 = kids.first().copied();
        let mut p0 = own_path.clone();
        while let Some(k) = k0.filter(|k| k.get("testName").is_none()) {
            let next_p = suite_child_path(&p0, k);
            self.suite_started(k, &next_p, true);
            p0 = next_p;
            k0 = k.objs("subsections").first().copied();
        }
        if kids.first().is_some_and(|k| k.get("testName").is_none()) {
            self.advisory(None);
        }
        let mut inner = vec![idx];
        inner.extend_from_slice(chain);
        for (j, k) in kids.iter().enumerate() {
            if k.get("testName").is_some() {
                let nxt = if j + 1 == kids.len() { next_suite.as_ref().map(|(n, p)| (*n, p.as_slice())) } else { None };
                self.case(k, idx, &inner, &own_path, nxt);
            } else {
                let nxt_for_child = match kids.get(j + 1).copied() {
                    Some(n) if n.get("testName").is_none() => Some((n, suite_child_path(&own_path, n))),
                    Some(_) => None,
                    None => next_suite.clone(),
                };
                self.suite(k, idx, &inner, &own_path, pending, None, nxt_for_child);
            }
        }
        self.flush(0);
        self.flush(1);
        if let Some(l) = launch {
            self.close_launch(l);
        }
        self.text(idx, chain, &tail, false);
        self.closed(o, idx);
        if let Some(g) = g {
            pending.push(g);
        }
        if text(o, "suiteName").ends_with(".xctest") {
            self.flush(2); // (the fast suites' test ends, once the bundle's suite ended)
        }
    }

    fn case(&mut self, o: &Obj, parent: usize, chain: &[usize], suite_path: &[String], next_suite: Option<(&Obj, &[String])>) {
        let (suite_leaf, raw_test) = (text(o, "suiteName"), text(o, "testName"));
        let mut path = suite_path.to_vec();
        if path.is_empty() && !suite_leaf.is_empty() {
            path.push(suite_leaf);
        }
        let (ident, test, symbol) = self.resolve_case_keys(&path, &raw_test);
        let was_early = self.started_early.remove(&ident);
        if !was_early {
            self.test_started(&ident, &test);
        }
        // (a test case's head as Xcode opens it: no location yet)
        let mut head = o.clone();
        head.remove("location");
        let idx = self.created(o, parent, Some(&head));
        let mut msgs = o.objs("messages");
        for (j, (error, chunk)) in chunks(&text(o, "emittedOutput")).into_iter().enumerate() {
            if error && !msgs.is_empty() {
                let m = msgs.remove(0);
                self.messages(&[m], idx);
            }
            self.text(idx, chain, &chunk, true);
            if j == 0 {
                self.flush(0); // (a failed test's end arrives after the next test's first line, Xcode 27.2)
            }
        }
        self.messages(&msgs, idx);
        self.closed(o, idx);
        if let Some((n, np)) = next_suite {
            self.suite_started(n, np, false); // (the next suite is announced as its suite's last test ends)
        }
        let meta = self.take_test(&ident);
        let failed = meta.as_ref().and_then(Val::as_obj).and_then(|m| m.text("testStatus")).is_none_or(|s| s == "Failure");
        let issues = if failed { self.issues.remove(&symbol).unwrap_or_default() } else { vec![] };
        if was_early {
            self.batched.push(Queued::Finished(meta));
            self.after_finish.push(Queued::Emitted(issues));
        } else if !issues.is_empty() {
            // (its end after the next test's first line, its issues after the next test's end)
            self.after_start.push(Queued::Finished(meta));
            self.after_finish.push(Queued::Emitted(issues));
        } else {
            self.after_finish.insert(0, Queued::Finished(meta));
            self.flush(1);
        }
        if let Some((n, np)) = next_suite {
            self.early_starts(n, np);
        }
    }

    fn run_target(&mut self, tg: &Obj, parent: usize, launches: &mut Vec<Obj>, launch_idx: Option<usize>, pending: &mut Vec<Val>) {
        let ti = self.created(tg, parent, None);
        self.run_target_body(tg, ti, launches, launch_idx, pending);
        self.closed(tg, ti);
    }

    fn run_target_body(&mut self, tg: &Obj, ti: usize, launches: &mut Vec<Obj>, launch_idx: Option<usize>, pending: &mut Vec<Val>) {
        // Scope suite/early-start deduplication per target run so multi-target & multi-configuration runs don't suppress later targets.
        self.announced.clear();
        self.started_early.clear();
        let name = text(tg, "title").replacen("Test target ", "", 1);
        self.target = name.clone();
        let lx = launches.iter().position(|x| text(x, "title") == format!("Launch {name}")).map(|k| launches.remove(k));
        let mut l = Launch::default();
        for wk in tg.objs("subsections") {
            // (a test process's section as Xcode opens it: titled with the process's name, its pid comes later)
            let mut head = wk.clone();
            if let Some(t) = head.text("title").map(String::from) {
                head.set("title", vs(PID_SUFFIX.replace(&t, "").into_owned()));
            }
            let wi = self.created(wk, ti, Some(&head));
            self.messages(&wk.objs("messages"), wi);
            let kids = wk.objs("subsections");
            let is_diag = |k: &Obj| k.t == "ActivityLogCommandInvocationSection";
            for dg in kids.iter().filter(|k| is_diag(k)) {
                let di = self.created(dg, wi, None);
                self.messages(&dg.objs("messages"), di);
                self.closed(dg, di);
            }
            self.advisory(None);
            if let (Some(lx), Some(li0), false) = (&lx, launch_idx, l.done || !l.open.is_empty()) {
                let li = self.created(lx, li0, None);
                self.messages(&lx.objs("messages"), li);
                let subs = lx.objs("subsections");
                for (j, sub) in subs.iter().enumerate() {
                    let si = self.created(sub, li, None);
                    self.messages(&sub.objs("messages"), si);
                    if j + 1 < subs.len() {
                        self.closed(sub, si);
                    } else {
                        l.open.push(((*sub).clone(), si));
                    }
                }
                l.open.push((lx.clone(), li));
                self.advisory(None);
            }
            let non_diag: Vec<&Obj> = kids.iter().copied().filter(|k| !is_diag(k)).collect();
            for (j, &k) in non_diag.iter().enumerate() {
                if k.get("testName").is_some() {
                    self.case(k, wi, &[wi], &[], None);
                } else {
                    let nxt = non_diag
                        .get(j + 1)
                        .copied()
                        .filter(|n| n.get("testName").is_none())
                        .map(|n| (n, suite_child_path(&[], n)));
                    self.suite(k, wi, &[wi], &[], pending, Some(&mut l), nxt);
                }
            }
            self.flush(0);
            self.flush(1);
            self.flush(2);
            self.close_launch(&mut l);
            self.closed(wk, wi);
        }
    }
}

/// The result stream's lines for a written run (root: the bundle's root record)
pub fn lines(w: &Writer, root: &str) -> Vec<String> {
    let p = &w.stream;
    let mut issues: HashMap<String, Vec<Val>> = HashMap::new();
    for iss in &w.issues {
        if let Some(n) = iss.as_obj().and_then(|o| o.text("testCaseName")) {
            issues.entry(n.into()).or_default().push(iss.clone());
        }
    }
    let info = o! { "StreamedActionResultInfo", actionIndex = vi(p.action_index as i64), resultIndex = vi(1) };
    let mut st = Stream {
        out: vec![],
        n: 0,
        info,
        target: String::new(),
        tests: p.tests.clone(),
        groups: p.groups.clone(),
        announced: HashMap::new(),
        started_early: HashSet::new(),
        after_start: vec![],
        after_finish: vec![],
        batched: vec![],
        issues,
    };
    st.ev("invocationStarted", "InvocationStartedEventPayload", p.meta.clone().map(|m| vec![("metadata", m)]).unwrap_or_default());
    let rec = p.record.as_ref().and_then(Val::as_obj).cloned().unwrap_or(Obj { t: "ActionRecord", f: vec![] });
    let head = Obj { t: "ActionRecordHead", f: rec.f.iter().filter(|(k, _)| ["runDestination", "schemeCommandName", "schemeTaskName", "startedTime", "title"].contains(k)).cloned().collect() };
    let action_info = || o! { "StreamedActionInfo", actionIndex = vi(p.action_index as i64) };
    st.ev("actionStarted", "ActionStartedEventPayload", vec![("actionInfo", action_info()), ("head", Val::Obj(head))]);
    let top = p.log.as_ref().and_then(Val::as_obj);
    if let Some(top) = top {
        let one = st.created(top, 0, None);
        let tops = top.objs("subsections");
        let launch = tops.iter().position(|x| x.text("title") == Some("Launch actions"));
        let cov = tops.iter().position(|x| x.text("domainType") == Some("com.apple.dt.IDE.UnitTestLogSection.Coverage"));
        let rest: Vec<usize> = (0..tops.len()).filter(|k| Some(*k) != launch && Some(*k) != cov).collect();
        let mut ids: HashMap<usize, usize> = HashMap::new();
        for k in launch.into_iter().chain(cov).chain(rest.iter().copied()) {
            ids.insert(k, st.created(tops[k], one, None));
        }
        st.messages(&top.objs("messages"), one);
        if let Some(c) = cov {
            st.messages(&tops[c].objs("messages"), ids[&c]);
        }
        let mut launches: Vec<Obj> = launch.map(|k| tops[k].objs("subsections").into_iter().cloned().collect()).unwrap_or_default();
        let launch_idx = launch.map(|k| ids[&k]);
        let mut pending = vec![];
        for &x in &rest {
            let xi = ids[&x];
            st.messages(&tops[x].objs("messages"), xi);
            if tops[x].text("title").is_some_and(|t| t.starts_with("Test target ")) {
                // Without -testPlan, "Test target <T>" sits directly under top_log (not wrapped in "Testing <cfg>").
                st.run_target_body(tops[x], xi, &mut launches, launch_idx, &mut pending);
            } else {
                for tg in tops[x].objs("subsections") {
                    if tg.text("title").is_some_and(|t| t.starts_with("Test target ")) {
                        st.run_target(tg, xi, &mut launches, launch_idx, &mut pending);
                    } else {
                        let gi = st.created(tg, xi, None);
                        st.messages(&tg.objs("messages"), gi);
                        for t2 in tg.objs("subsections") {
                            st.run_target(t2, gi, &mut launches, launch_idx, &mut pending);
                        }
                        st.closed(tg, gi);
                    }
                }
            }
            st.advisory(Some(1.0));
            st.advisory(None);
            st.advisory(Some(1.0));
            st.closed(tops[x], xi);
        }
        st.advisory(Some(1.0));
        for g in pending {
            st.ev("testSuiteFinished", "TestEventPayload", vec![("resultInfo", st.info.clone()), ("testIdentifier", g)]);
        }
        if let Some(c) = cov {
            let ci = ids[&c];
            let mut held = None;
            for sub in tops[c].objs("subsections") {
                let si = st.created(sub, ci, None);
                st.messages(&sub.objs("messages"), si);
                if sub.text("title") == Some("Pre-processing target built products") {
                    held = Some((sub, si));
                    continue;
                }
                st.closed(sub, si);
            }
            if let Some((sub, si)) = held {
                st.closed(sub, si);
            }
        }
        if let Some(k) = launch {
            st.closed(tops[k], ids[&k]);
        }
        if let Some(c) = cov {
            st.closed(tops[c], ids[&c]);
        }
    }
    if let Some(Val::Obj(act)) = &p.action {
        let mut res = Obj { t: act.t, f: act.f.iter().filter(|(k, _)| *k != "logRef" && *k != "diagnosticsRef").cloned().collect() };
        if let Some(Val::Obj(c)) = res.get("coverage").cloned() {
            // (the stream's coverage: whether there is any, not where)
            res.set("coverage", Val::Obj(Obj { t: c.t, f: c.f.into_iter().filter(|(k, _)| *k == "hasCoverageData").collect() }));
        }
        let build = p.build.as_ref().and_then(Val::as_obj).map(|b| Obj { t: b.t, f: b.f.iter().filter(|(k, _)| *k != "logRef").cloned().collect() });
        let tail = o! { "ActionRecordTail", actionResult = res, buildResult = build, endedTime = rec.get("endedTime").cloned() };
        st.ev("actionFinished", "ActionFinishedEventPayload", vec![("actionInfo", action_info()), ("tail", tail)]);
    }
    if let Some(top) = top {
        st.closed(top, 1);
    }
    st.ev("invocationFinished", "InvocationFinishedEventPayload", vec![("recordRef", Val::Ref(root.into(), Some("ActionsInvocationRecord")))]);
    st.out
}

pub fn write(w: &Writer, root: &str, path: &Path) -> Result<()> {
    let text: String = lines(w, root).into_iter().map(|l| l + "\n").collect();
    std::fs::write(path, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_json_lines() {
        let l = line("advisoryMessage", "AdvisoryMessageEventPayload", vec![("message", vs("Testing…")), ("progress", vd(1.0))], &[]);
        assert_eq!(
            l,
            r#"{"_type":{"_name":"StreamedEvent"},"name":{"_type":{"_name":"String"},"_value":"advisoryMessage"},"structuredPayload":{"_type":{"_name":"AdvisoryMessageEventPayload","_supertype":{"_name":"AnyStreamedEventPayload"}},"message":{"_type":{"_name":"String"},"_value":"Testing…"},"progress":{"_type":{"_name":"Double"},"_value":"1.0"}}}"#
        );
        let c = chunks("Test Case '-[T.C a]' started.\nprinted 1\nprinted 2\n/s/C.swift:7: error: -[T.C a] : XCTAssertTrue failed\nTest Case '-[T.C a]' failed (0.1 seconds).\n");
        assert_eq!(
            c,
            vec![
                (false, "Test Case '-[T.C a]' started.\n".into()),
                (false, "printed 1\nprinted 2\n".into()),
                (true, "/s/C.swift:7: error: -[T.C a] : XCTAssertTrue failed\n".into()),
                (false, "Test Case '-[T.C a]' failed (0.1 seconds).\n".into())
            ]
        );
        assert_eq!(chunks("Test Case 'x' started.\nlog\nTest Case 'x' passed (0.0 seconds).\n").len(), 2);
        // (an empty array has no "_values"; a reference's type with its supertypes; a command's tail says its exit code)
        assert_eq!(js(&Val::Arr(vec![]), None), json!({"_type": {"_name": "Array"}}));
        let r = js(&Val::Ref("0~abc".into(), Some("ActionTestSummary")), None);
        assert_eq!(r["targetType"]["supertype"]["name"]["_value"], "ActionTestSummaryIdentifiableObject");
        let sec = Obj { t: "ActivityLogCommandInvocationSection", f: vec![("domainType", vs("d")), ("title", vs("t")), ("commandDetails", vs("c")), ("emittedOutput", vs("")), ("duration", vd(0.5))] };
        let (head, sup) = part(&sec, &HEAD_KEYS, "Head");
        assert_eq!((head.as_obj().unwrap().t, sup), ("ActivityLogCommandInvocationSectionHead", vec!["ActivityLogSectionHead"]));
        let (tail, _) = part(&sec, &TAIL_KEYS, "Tail");
        assert_eq!(tail.as_obj().unwrap().text("exitCode"), Some("0"));
    }

    #[test]
    fn stream_without_test_plan_emits_objc_nested_swift_testing_and_free_functions() {
        use super::super::model::{Issue, Launch as ModelLaunch, Summary, Target, Test};
        let d = std::env::temp_dir().join(format!("xct-stream-fix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let log_path = d.join("run.log");
        let log_text = concat!(
            "Test Suite 'All tests' started at 2026-11-28 10:00:00.000.\n",
            "Test Suite 'DemoTests.xctest' started at 2026-11-28 10:00:00.001.\n",
            "Test Suite 'ObjCTests' started at 2026-11-28 10:00:00.002.\n",
            "Test Case '-[ObjCTests testLegacy]' started.\n",
            "/src/ObjCTests.m:12: error: -[ObjCTests testLegacy] : XCTAssertTrue failed\n",
            "Test Case '-[ObjCTests testLegacy]' failed (0.010 seconds).\n",
            "Test Suite 'ObjCTests' failed at 2026-11-28 10:00:00.012.\n",
            "\t Executed 1 test, with 1 failure (0 unexpected) in 0.010 (0.010) seconds\n",
            "Test Suite 'DemoTests.xctest' failed at 2026-11-28 10:00:00.013.\n",
            "\t Executed 1 test, with 1 failure (0 unexpected) in 0.010 (0.012) seconds\n",
            "Test Suite 'All tests' failed at 2026-11-28 10:00:00.014.\n",
            "\t Executed 1 test, with 1 failure (0 unexpected) in 0.010 (0.014) seconds\n",
            "◇ Test run started.\n",
            "◇ Suite Second started.\n",
            "◇ Suite Inner started.\n",
            "◇ Test same() started.\n",
            "✘ Test same() failed after 0.010 seconds with 1 issue.\n",
            "✘ Suite Inner failed after 0.010 seconds with 1 issue.\n",
            "✘ Suite Second failed after 0.010 seconds with 1 issue.\n",
            "◇ Test shared() started.\n",
            "✘ Test shared() failed after 0.010 seconds with 1 issue.\n",
        );
        std::fs::write(&log_path, log_text).unwrap();

        let mut objc = Test::new("ObjCTests", "testLegacy");
        objc.result = "failed".into();
        objc.duration = Some(0.010);
        objc.failures.push(Issue::new(Some("/src/ObjCTests.m".into()), Some(12), "XCTAssertTrue failed"));

        let mut nested = Test {
            class: "DemoTests.Second.Inner".into(),
            name: "same()".into(),
            identifier: "Second/Inner/same()".into(),
            suite: Some(vec!["Second".into(), "Inner".into()]),
            swift_testing: true,
            result: "failed".into(),
            duration: Some(0.010),
            ..Default::default()
        };
        nested.failures.push(Issue::new(Some("/src/Nested.swift".into()), Some(22), "Expectation failed: x == 1"));

        let mut free_fn = Test {
            class: "DemoTests".into(),
            name: "shared()".into(),
            identifier: "shared()".into(),
            suite: Some(vec![]),
            swift_testing: true,
            result: "failed".into(),
            duration: Some(0.010),
            ..Default::default()
        };
        free_fn.failures.push(Issue::new(Some("/src/Free.swift".into()), Some(7), "Expectation failed: ok"));

        let summary = Summary {
            platform: "ios".into(),
            started_unix: 1_700_000_000.0,
            duration: 0.1,
            result: "failed".into(),
            out: d.display().to_string(),
            project: Some("Demo".into()),
            scheme: Some("Demo".into()),
            test_plan: None, // Explicitly omit -testPlan!
            collect_diagnostics: Some("never".into()),
            targets: vec![Target {
                name: "DemoTests".into(),
                kind: "logic".into(),
                result: "failed".into(),
                duration: 0.05,
                log: Some(log_path.display().to_string()),
                pid: Some(42),
                process: Some("xctest".into()),
                launch: Some(ModelLaunch { time: 1_700_000_000.0, duration: 0.01, path: "/bin/xctest".into(), pid: Some(42), ..Default::default() }),
                tests: vec![objc, nested, free_fn],
                ..Default::default()
            }],
            ..Default::default()
        };

        let bundle = d.join("out.xcresult");
        let mut w = Writer::new(&summary, &bundle, None, &bundle).unwrap();
        assert!(!w.plan_used);
        let root = w.write().unwrap();
        let evs: Vec<Value> = lines(&w, &root)
            .into_iter()
            .map(|l| serde_json::from_str(&l).unwrap())
            .collect();

        let started_ids: Vec<String> = evs
            .iter()
            .filter(|e| e["name"]["_value"] == "testStarted")
            .filter_map(|e| e["structuredPayload"]["testIdentifier"]["identifier"]["_value"].as_str().map(String::from))
            .collect();
        let finished_ids: Vec<String> = evs
            .iter()
            .filter(|e| e["name"]["_value"] == "testFinished")
            .filter_map(|e| e["structuredPayload"]["test"]["identifier"]["_value"].as_str().map(String::from))
            .collect();
        let issue_cases: Vec<String> = evs
            .iter()
            .filter(|e| e["name"]["_value"] == "issueEmitted")
            .filter_map(|e| e["structuredPayload"]["issue"]["testCaseName"]["_value"].as_str().map(String::from))
            .collect();
        let suite_started: Vec<String> = evs
            .iter()
            .filter(|e| e["name"]["_value"] == "testSuiteStarted")
            .filter_map(|e| e["structuredPayload"]["testIdentifier"]["name"]["_value"].as_str().map(String::from))
            .collect();
        let created_titles: Vec<String> = evs
            .iter()
            .filter(|e| e["name"]["_value"] == "logSectionCreated")
            .filter_map(|e| e["structuredPayload"]["head"]["title"]["_value"].as_str().map(String::from))
            .collect();

        for want in ["ObjCTests/testLegacy", "Second/Inner/same()", "shared()"] {
            assert!(started_ids.contains(&want.to_string()), "missing testStarted for {want}: {started_ids:?}");
            assert!(finished_ids.contains(&want.to_string()), "missing testFinished for {want}: {finished_ids:?}");
        }
        for want in ["ObjCTests.testLegacy", "Second.Inner.same()", "shared()"] {
            assert!(issue_cases.contains(&want.to_string()), "missing issueEmitted for {want}: {issue_cases:?}");
        }
        assert!(suite_started.contains(&"All tests".to_string()), "missing All tests suiteStarted: {suite_started:?}");
        assert!(suite_started.contains(&"DemoTests.xctest".to_string()), "missing .xctest suiteStarted: {suite_started:?}");
        assert!(created_titles.contains(&"Launch DemoTests".to_string()), "missing Launch DemoTests section: {created_titles:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stream_disambiguates_same_leaf_nested_suites_retries_and_multi_config() {
        use super::super::model::{Issue, Iteration, Repetition, Summary, Target, Test};
        let d = std::env::temp_dir().join(format!("xct-stream-disambig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();

        let log_a = d.join("cfg_a.log");
        let log_a_text = concat!(
            "Test Suite 'All tests' started at 2026-11-28 10:00:00.000.\n",
            "Test Suite 'DemoTests.xctest' started at 2026-11-28 10:00:00.001.\n",
            "Test Suite 'FlakyTests' started at 2026-11-28 10:00:00.002.\n",
            "Test Case '-[DemoTests.FlakyTests testFlaky]' started (Iteration 1 of 2).\n",
            "/src/FlakyTests.swift:10: error: -[DemoTests.FlakyTests testFlaky] : first try failed\n",
            "Test Case '-[DemoTests.FlakyTests testFlaky]' failed (0.010 seconds).\n",
            "Test Case '-[DemoTests.FlakyTests testFlaky]' started (Iteration 2 of 2).\n",
            "Test Case '-[DemoTests.FlakyTests testFlaky]' passed (0.010 seconds).\n",
            "Test Suite 'FlakyTests' passed at 2026-11-28 10:00:00.025.\n",
            "\t Executed 2 tests, with 1 failure (0 unexpected) in 0.020 (0.023) seconds\n",
            "Test Suite 'DemoTests.xctest' passed at 2026-11-28 10:00:00.026.\n",
            "\t Executed 2 tests, with 1 failure (0 unexpected) in 0.020 (0.025) seconds\n",
            "Test Suite 'All tests' passed at 2026-11-28 10:00:00.027.\n",
            "\t Executed 2 tests, with 1 failure (0 unexpected) in 0.020 (0.027) seconds\n",
            "◇ Test run started.\n",
            "◇ Suite First started.\n",
            "◇ Suite Inner started.\n",
            "◇ Test same() started.\n",
            "✔ Test same() passed after 0.010 seconds.\n",
            "✔ Suite Inner passed after 0.010 seconds.\n",
            "✔ Suite First passed after 0.010 seconds.\n",
            "◇ Suite Second started.\n",
            "◇ Suite Inner started.\n",
            "◇ Test same() started.\n",
            "✘ Test same() failed after 0.010 seconds with 1 issue.\n",
            "✘ Suite Inner failed after 0.010 seconds with 1 issue.\n",
            "✘ Suite Second failed after 0.010 seconds with 1 issue.\n",
        );
        std::fs::write(&log_a, log_a_text).unwrap();

        let log_b = d.join("cfg_b.log");
        let log_b_text = concat!(
            "Test Suite 'All tests' started at 2026-11-28 10:00:01.000.\n",
            "Test Suite 'DemoTests.xctest' started at 2026-11-28 10:00:01.001.\n",
            "Test Suite 'FlakyTests' started at 2026-11-28 10:00:01.002.\n",
            "Test Case '-[DemoTests.FlakyTests testFlaky]' started.\n",
            "/src/FlakyTests.swift:10: error: -[DemoTests.FlakyTests testFlaky] : configB failed\n",
            "Test Case '-[DemoTests.FlakyTests testFlaky]' failed (0.010 seconds).\n",
            "Test Suite 'FlakyTests' failed at 2026-11-28 10:00:01.015.\n",
            "\t Executed 1 test, with 1 failure (0 unexpected) in 0.010 (0.013) seconds\n",
            "Test Suite 'DemoTests.xctest' failed at 2026-11-28 10:00:01.016.\n",
            "\t Executed 1 test, with 1 failure (0 unexpected) in 0.010 (0.015) seconds\n",
            "Test Suite 'All tests' failed at 2026-11-28 10:00:01.017.\n",
            "\t Executed 1 test, with 1 failure (0 unexpected) in 0.010 (0.017) seconds\n",
        );
        std::fs::write(&log_b, log_b_text).unwrap();

        let mut flaky_a = Test::new("DemoTests.FlakyTests", "testFlaky");
        flaky_a.result = "passed".into();
        flaky_a.duration = Some(0.020);
        flaky_a.repetition = Some(Repetition { mode: Some("RunRetryOnFailure".into()), total: Some(2), relaunch: false });
        flaky_a.iterations = vec![
            Iteration {
                iteration: 1,
                result: "failed".into(),
                duration: Some(0.010),
                failures: vec![Issue::new(Some("/src/FlakyTests.swift".into()), Some(10), "first try failed")],
                ..Default::default()
            },
            Iteration {
                iteration: 2,
                result: "passed".into(),
                duration: Some(0.010),
                ..Default::default()
            },
        ];

        let first_inner = Test {
            class: "DemoTests.First.Inner".into(),
            name: "same()".into(),
            identifier: "First/Inner/same()".into(),
            suite: Some(vec!["First".into(), "Inner".into()]),
            swift_testing: true,
            result: "passed".into(),
            duration: Some(0.010),
            ..Default::default()
        };

        let mut second_inner = Test {
            class: "DemoTests.Second.Inner".into(),
            name: "same()".into(),
            identifier: "Second/Inner/same()".into(),
            suite: Some(vec!["Second".into(), "Inner".into()]),
            swift_testing: true,
            result: "failed".into(),
            duration: Some(0.010),
            ..Default::default()
        };
        second_inner.failures.push(Issue::new(Some("/src/Second.swift".into()), Some(9), "second failed"));

        let mut flaky_b = Test::new("DemoTests.FlakyTests", "testFlaky");
        flaky_b.result = "failed".into();
        flaky_b.duration = Some(0.010);
        flaky_b.failures.push(Issue::new(Some("/src/FlakyTests.swift".into()), Some(10), "configB failed"));

        let summary = Summary {
            platform: "ios".into(),
            started_unix: 1_700_000_000.0,
            duration: 0.2,
            result: "failed".into(),
            out: d.display().to_string(),
            project: Some("Demo".into()),
            scheme: Some("Demo".into()),
            test_plan: Some("Plan".into()),
            collect_diagnostics: Some("never".into()),
            targets: vec![
                Target {
                    name: "DemoTests".into(),
                    kind: "logic".into(),
                    result: "failed".into(),
                    configuration: Some("ConfigA".into()),
                    duration: 0.05,
                    log: Some(log_a.display().to_string()),
                    pid: Some(41),
                    process: Some("xctest".into()),
                    tests: vec![flaky_a, first_inner, second_inner],
                    ..Default::default()
                },
                Target {
                    name: "DemoTests".into(),
                    kind: "logic".into(),
                    result: "failed".into(),
                    configuration: Some("ConfigB".into()),
                    duration: 0.05,
                    log: Some(log_b.display().to_string()),
                    pid: Some(42),
                    process: Some("xctest".into()),
                    tests: vec![flaky_b],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let bundle = d.join("out.xcresult");
        let mut w = Writer::new(&summary, &bundle, None, &bundle).unwrap();
        let root = w.write().unwrap();
        let evs: Vec<Value> = lines(&w, &root)
            .into_iter()
            .map(|l| serde_json::from_str(&l).unwrap())
            .collect();

        let suite_started_ids: Vec<String> = evs
            .iter()
            .filter(|e| e["name"]["_value"] == "testSuiteStarted")
            .filter_map(|e| e["structuredPayload"]["testIdentifier"]["identifier"]["_value"].as_str().map(String::from))
            .collect();
        let suite_finished_ids: Vec<String> = evs
            .iter()
            .filter(|e| e["name"]["_value"] == "testSuiteFinished")
            .filter_map(|e| e["structuredPayload"]["testIdentifier"]["identifier"]["_value"].as_str().map(String::from))
            .collect();
        for want in ["First/Inner", "Second/Inner"] {
            assert!(suite_started_ids.contains(&want.to_string()), "missing testSuiteStarted for {want}: {suite_started_ids:?}");
            assert!(suite_finished_ids.contains(&want.to_string()), "missing testSuiteFinished for {want}: {suite_finished_ids:?}");
        }

        let finished: Vec<(String, String, String)> = evs
            .iter()
            .filter(|e| e["name"]["_value"] == "testFinished")
            .map(|e| {
                let t = &e["structuredPayload"]["test"];
                (
                    t["identifier"]["_value"].as_str().unwrap_or("").to_string(),
                    t["testStatus"]["_value"].as_str().unwrap_or("").to_string(),
                    t["identifierURL"]["_value"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();

        let flaky_runs: Vec<(&str, &str)> = finished
            .iter()
            .filter(|(id, _, _)| id == "FlakyTests/testFlaky()")
            .map(|(_, st, url)| (st.as_str(), url.as_str()))
            .collect();
        assert_eq!(flaky_runs.len(), 3, "expected 3 distinct FlakyTests/testFlaky() invocations: {flaky_runs:?}");
        assert_eq!(flaky_runs[0].0, "Failure");
        assert!(flaky_runs[0].1.ends_with("config=ConfigA&i=1"), "unexpected iter 1 URL: {}", flaky_runs[0].1);
        assert_eq!(flaky_runs[1].0, "Success");
        assert!(flaky_runs[1].1.ends_with("config=ConfigA&i=2"), "unexpected iter 2 URL: {}", flaky_runs[1].1);
        assert_eq!(flaky_runs[2].0, "Failure");
        assert!(flaky_runs[2].1.ends_with("config=ConfigB"), "unexpected ConfigB URL: {}", flaky_runs[2].1);

        assert!(finished.iter().any(|(id, st, _)| id == "First/Inner/same()" && st == "Success"), "missing First/Inner/same() Success: {finished:?}");
        assert!(finished.iter().any(|(id, st, _)| id == "Second/Inner/same()" && st == "Failure"), "missing Second/Inner/same() Failure: {finished:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
