//! A read-only element tree for Interface Builder and Core Data documents: elements and attributes in document order,
//! ElementTree's find paths (`a/b`, `*`, `.`, `[@key='v']`) and expat's parse error wording
use quick_xml::events::Event;

#[derive(Debug, Default)]
pub struct El {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub kids: Vec<El>,
    /// the character data before the first child (`Element.text`)
    pub text: Option<String>,
}

impl El {
    pub fn get(&self, k: &str) -> Option<&str> {
        self.attrs.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
    }

    pub fn has(&self, k: &str) -> bool {
        self.get(k).is_some()
    }

    /// The attribute names that are not in `allowed`, sorted
    pub fn unknown_attrs(&self, allowed: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = self.attrs.iter().map(|(k, _)| k.clone()).filter(|k| !allowed.contains(&k.as_str())).collect();
        v.sort();
        v
    }

    pub fn attr_names(&self) -> Vec<&str> {
        self.attrs.iter().map(|(k, _)| k.as_str()).collect()
    }

    pub fn find(&self, path: &str) -> Option<&El> {
        self.findall(path).into_iter().next()
    }

    pub fn findall(&self, path: &str) -> Vec<&El> {
        let mut cur = vec![self];
        for step in path.split('/') {
            let (name, pred) = match step.split_once("[@") {
                Some((n, p)) => {
                    let (k, v) = p.trim_end_matches(']').split_once('=').unwrap();
                    (n, Some((k, v.trim_matches('\''))))
                }
                None => (step, None),
            };
            let matches = |e: &El| (name == "*" || e.tag == name) && pred.is_none_or(|(k, v)| e.get(k) == Some(v));
            cur = if name == "." {
                cur.into_iter().filter(|e| pred.is_none_or(|(k, v)| e.get(k) == Some(v))).collect()
            } else {
                cur.into_iter().flat_map(|e| e.kids.iter().filter(|k| matches(k))).collect()
            };
        }
        cur
    }

    /// This element and every descendant, in document order (`Element.iter()`)
    pub fn iter(&self) -> Vec<&El> {
        fn walk<'a>(e: &'a El, out: &mut Vec<&'a El>) {
            out.push(e);
            e.kids.iter().for_each(|k| walk(k, out));
        }
        let mut out = vec![];
        walk(self, &mut out);
        out
    }

    pub fn iter_tag(&self, tag: &str) -> Vec<&El> {
        self.iter().into_iter().filter(|e| e.tag == tag).collect()
    }
}

/// Why a document did not parse: expat's message with its line and column, or (as Python's lookup of a declared
/// encoding it has no codec for) a failure outside the parser
#[derive(Debug, PartialEq)]
pub enum XmlErr {
    Parse(String),
    Lookup(String),
}

/// Line and column (characters) of a byte offset, as expat reports them
fn position(text: &[u8], pos: usize) -> String {
    let pre = &text[..pos.min(text.len())];
    let line = pre.iter().filter(|&&c| c == b'\n').count() + 1;
    let col = String::from_utf8_lossy(&pre[pre.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1)..]).chars().count();
    format!("line {line}, column {col}")
}

/// expat's checks of the XML declaration (version 1.x first, then encoding, then standalone yes / no) and the
/// declared encoding: UTF-8, ASCII and Latin-1 by name, other ASCII-compatible codecs for ASCII text; the text as UTF-8
fn declaration(text: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>, XmlErr> {
    let bad = |pos: usize| Err(XmlErr::Parse(format!("XML declaration not well-formed: {}", position(text, pos))));
    let bom = if text.starts_with(b"\xEF\xBB\xBF") { 3 } else { 0 };
    if !text[bom..].starts_with(b"<?xml") || !text.get(bom + 5).is_some_and(|c| c.is_ascii_whitespace() || *c == b'?') {
        return Ok(text.into());
    }
    let Some(end) = text.windows(2).position(|w| w == b"?>") else { return Ok(text.into()) };
    let (mut p, mut seen, mut encoding) = (bom + 5, 0, None);
    loop {
        while p < end && text[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= end {
            break;
        }
        let name_at = p;
        while p < end && text[p].is_ascii_alphabetic() {
            p += 1;
        }
        let name = &text[name_at..p];
        let rank = match name {
            b"version" => 1,
            b"encoding" => 2,
            b"standalone" => 3,
            _ => 9,
        };
        if rank <= seen || rank == 9 || (seen == 0 && rank != 1) {
            return bad(name_at);
        }
        seen = rank;
        while p < end && text[p].is_ascii_whitespace() {
            p += 1;
        }
        if text.get(p) != Some(&b'=') {
            return bad(p);
        }
        p += 1;
        while p < end && text[p].is_ascii_whitespace() {
            p += 1;
        }
        let q = text[p];
        if q != b'"' && q != b'\'' {
            return bad(p);
        }
        let v0 = p + 1;
        let Some(len) = text[v0..end].iter().position(|c| *c == q) else { return bad(v0) };
        let v = &text[v0..v0 + len];
        p = v0 + len + 1;
        match rank {
            1 if v.len() < 3 || !v.starts_with(b"1.") || !v[2..].iter().all(u8::is_ascii_digit) => return bad(v0),
            2 => {
                let ok = |i: usize, c: &u8| c.is_ascii_alphabetic() || (i > 0 && (c.is_ascii_digit() || b"._-".contains(c)));
                if let Some(i) = v.iter().enumerate().position(|(i, c)| !ok(i, c)).or(v.is_empty().then_some(0)) {
                    return bad(v0 + i);
                }
                encoding = Some((String::from_utf8_lossy(v).into_owned(), v0));
            }
            3 if v != b"yes" && v != b"no" => return bad(v0),
            _ => {}
        }
    }
    if seen == 0 {
        return bad(bom + 6);
    }
    let Some((enc, at)) = encoding else { return Ok(text.into()) };
    let norm: String = enc.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '_' }).collect();
    let non_ascii = text.iter().position(|c| *c >= 0x80);
    match norm.as_str() {
        "utf_8" | "utf8" | "u8" | "utf" | "cp65001" | "utf_8_sig" => Ok(text.into()),
        n if n.starts_with("utf_16") || n.starts_with("utf_32") || n.starts_with("utf16") || n.starts_with("utf32") => {
            Err(XmlErr::Parse(format!("encoding specified in XML declaration is incorrect: {}", position(text, at))))
        }
        "ascii" | "us_ascii" | "646" | "us" | "cp367" | "csascii" | "ibm367" | "iso646_us" => match non_ascii {
            Some(i) => Err(XmlErr::Parse(format!("not well-formed (invalid token): {}", position(text, i)))),
            None => Ok(text.into()),
        },
        "latin_1" | "latin1" | "latin" | "l1" | "iso_8859_1" | "iso8859_1" | "8859" | "cp819" | "ibm819" | "iso_ir_100" | "csisolatin1" => {
            Ok(text.iter().map(|&b| b as char).collect::<String>().into_bytes().into())
        }
        n if non_ascii.is_none() && (n.starts_with("cp") || n.starts_with("iso8859") || n.starts_with("iso_8859") || n.starts_with("windows_") || n.starts_with("mac_") || n.starts_with("koi8")) => {
            Ok(text.into())
        }
        _ => Err(XmlErr::Lookup(format!("unknown encoding: {enc}"))),
    }
}

/// Parses a document
pub fn parse(text: &[u8]) -> Result<El, XmlErr> {
    let text: &[u8] = &declaration(text)?;
    parse_utf8(text).map_err(XmlErr::Parse)
}

fn parse_utf8(text: &[u8]) -> Result<El, String> {
    let mut r = quick_xml::Reader::from_reader(text);
    let mut stack: Vec<El> = vec![];
    let mut root: Option<El> = None;
    let at = |pos: usize| position(text, pos);
    loop {
        let start = r.buffer_position() as usize;
        let ev = r.read_event().map_err(|e| {
            use quick_xml::errors::{Error, IllFormedError, SyntaxError};
            let pos = r.error_position() as usize;
            match e {
                Error::IllFormed(IllFormedError::MismatchedEndTag { .. }) => format!("mismatched tag: {}", at(pos + 2)),
                Error::Syntax(
                    SyntaxError::UnclosedTag | SyntaxError::UnclosedPI | SyntaxError::UnclosedXmlDecl | SyntaxError::UnclosedComment | SyntaxError::UnclosedCData | SyntaxError::UnclosedDoctype,
                ) => format!("unclosed token: {}", at(pos)),
                _ => format!("not well-formed (invalid token): {}", at(pos)),
            }
        })?;
        let open = |e: &quick_xml::events::BytesStart| -> Result<El, String> {
            let mut el = El { tag: AsRef::<str>::as_ref(&e.name()).to_string(), ..Default::default() };
            for a in e.attributes() {
                let a = a.map_err(|e| match e {
                    quick_xml::events::attributes::AttrError::Duplicated(p, _) => format!("duplicate attribute: {}", at(start + p)),
                    _ => format!("not well-formed (invalid token): {}", at(start)),
                })?;
                let v = attr_value(&a.value).ok_or_else(|| format!("undefined entity: {}", at(start)))?;
                el.attrs.push((AsRef::<str>::as_ref(&a.key).to_string(), v));
            }
            Ok(el)
        };
        match ev {
            Event::Start(_) | Event::Empty(_) if root.is_some() => return Err(format!("junk after document element: {}", at(start))),
            Event::Start(e) => stack.push(open(&e)?),
            Event::Empty(e) => {
                let el = open(&e)?;
                match stack.last_mut() {
                    Some(p) => p.kids.push(el),
                    None => root = Some(el),
                }
            }
            Event::End(_) => {
                let el = stack.pop().unwrap();
                match stack.last_mut() {
                    Some(p) => p.kids.push(el),
                    None => root = Some(el),
                }
            }
            Event::Text(t) => {
                let raw: &str = t.as_ref();
                lead_text(&mut stack, &raw.replace("\r\n", "\n").replace('\r', "\n"));
                if (stack.is_empty() && raw.bytes().any(|c| !c.is_ascii_whitespace())) || attr_value(raw).is_none() {
                    let off = raw.bytes().position(|c| c == b'&' || !c.is_ascii_whitespace()).unwrap_or(0);
                    let what = if stack.is_empty() {
                        if root.is_some() {
                            "junk after document element"
                        } else {
                            "syntax error"
                        }
                    } else {
                        "undefined entity"
                    };
                    return Err(format!("{what}: {}", at(start + off)));
                }
            }
            Event::GeneralRef(g) if !stack.is_empty() => {
                let Some(v) = attr_value(&format!("&{};", AsRef::<str>::as_ref(&g))) else { return Err(format!("undefined entity: {}", at(start))) };
                lead_text(&mut stack, &v);
            }
            Event::CData(t) => lead_text(&mut stack, AsRef::<str>::as_ref(&t)),
            Event::Eof => break,
            _ => {}
        }
    }
    root.filter(|_| stack.is_empty()).ok_or_else(|| format!("no element found: {}", at(text.len())))
}

/// Character data joins the open element's text while it has no child yet
fn lead_text(stack: &mut [El], t: &str) {
    if let Some(e) = stack.last_mut().filter(|e| e.kids.is_empty()) {
        e.text.get_or_insert_with(String::new).push_str(t);
    }
}

/// An attribute value as expat gives it: literal tabs and line breaks become spaces, references are resolved
fn attr_value(raw: &str) -> Option<String> {
    let s = raw.replace("\r\n", " ").replace(['\r', '\n', '\t'], " ");
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let end = rest[i..].find(';')? + i;
        let name = &rest[i + 1..end];
        out.push(match name {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "apos" => '\'',
            "quot" => '"',
            n if n.starts_with("#x") => char::from_u32(u32::from_str_radix(&n[2..], 16).ok()?)?,
            n if n.starts_with('#') => char::from_u32(n[1..].parse().ok()?)?,
            _ => return None,
        });
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_errors() {
        for (s, e) in [
            ("<?xml version=\"2.0\"?><a/>", "XML declaration not well-formed: line 1, column 15"),
            ("<?xml encoding=\"UTF-8\"?><a/>", "XML declaration not well-formed: line 1, column 6"),
            ("<?xml version=\"1.0\" encoding=\"7\"?><a/>", "XML declaration not well-formed: line 1, column 30"),
            ("<?xml version=\"1.0\" standalone=\"yes\" encoding=\"UTF-8\"?><a/>", "XML declaration not well-formed: line 1, column 37"),
        ] {
            assert_eq!(parse(s.as_bytes()).unwrap_err(), XmlErr::Parse(e.into()), "{s:?}");
        }
        assert_eq!(parse(b"<?xml version=\"1.0\" encoding=\"YES\"?><a/>").unwrap_err(), XmlErr::Lookup("unknown encoding: YES".into()));
        let d = parse(b"<a x='1&#10;2'><b key='k'><c/></b><b id='2'/></a>").unwrap();
        assert_eq!(d.get("x"), Some("1\n2"));
        assert_eq!(d.find("b[@key='k']/c").map(|e| e.tag.as_str()), Some("c"));
        assert_eq!(d.findall("*").len(), 2);
        assert_eq!(d.findall("./b").len(), 2);
        assert_eq!(d.iter().len(), 4);
        let t = parse(b"<a>x &amp; y<![CDATA[<z>]]><b/>tail</a>").unwrap();
        assert_eq!(t.text.as_deref(), Some("x & y<z>"));
        assert_eq!(t.kids[0].text, None);
        for (s, e) in [
            ("", "no element found: line 1, column 0"),
            ("<a></b>", "mismatched tag: line 1, column 5"),
            ("<a/><b/>", "junk after document element: line 1, column 4"),
            ("<a>&foo;</a>", "undefined entity: line 1, column 3"),
            ("<?xml version='1.0'?>\n<a>\n<b>\n", "no element found: line 4, column 0"),
        ] {
            assert_eq!(parse(s.as_bytes()).unwrap_err(), XmlErr::Parse(e.into()), "{s:?}");
        }
    }
}
