//! project.pbxproj: the OpenStep (ASCII) property list Xcode writes, read as CoreFoundation's old-style plist reader
//! reads it (plutil on macOS checked the escapes). Every scalar is a string (`objectVersion = 56` gives "56").
//!
//! ```ignore
//! let p = pbxproj::read(Path::new("App.xcodeproj/project.pbxproj"))?;
//! let root = p.root().unwrap();                       // the PBXProject
//! for (id, t) in p.refs(root, "targets") { ... }     // its targets, resolved
//! p.object(id).and_then(|o| pbxproj::str(o, "name"))
//! ```
use anyhow::{bail, Context, Result};
use plist::{Dictionary, Value};
use std::path::Path;

/// A parsed project.pbxproj: the whole document (archiveVersion, objects, rootObject, ...)
#[derive(Debug, Clone, Default)]
pub struct Pbxproj {
    pub doc: Dictionary,
}

pub fn read(path: &Path) -> Result<Pbxproj> {
    let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = decode_openstep_text(&raw).with_context(|| format!("decoding {}", path.display()))?;
    match parse(&text).with_context(|| path.display().to_string())? {
        Value::Dictionary(doc) => Ok(Pbxproj { doc }),
        _ => bail!("{}: not a dictionary", path.display()),
    }
}

/// A string field of an object
pub fn str<'a>(o: &'a Dictionary, key: &str) -> Option<&'a str> {
    o.get(key)?.as_string()
}

impl Pbxproj {
    /// the objects table (id -> object)
    pub fn objects(&self) -> Option<&Dictionary> {
        self.doc.get("objects")?.as_dictionary()
    }

    pub fn object(&self, id: &str) -> Option<&Dictionary> {
        self.objects()?.get(id)?.as_dictionary()
    }

    /// the PBXProject (rootObject)
    pub fn root(&self) -> Option<&Dictionary> {
        self.object(str(&self.doc, "rootObject")?)
    }

    /// The objects an id list of `o` names (`targets`, `buildConfigurations`, `children`, ...), in order; ids with no
    /// object are left out
    pub fn refs<'a>(&'a self, o: &'a Dictionary, key: &str) -> Vec<(&'a str, &'a Dictionary)> {
        let ids = o.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        ids.iter().filter_map(|v| v.as_string()).filter_map(|id| Some((id, self.object(id)?))).collect()
    }

    /// The object an id field of `o` names (`buildConfigurationList`, `mainGroup`, ...)
    pub fn get<'a>(&'a self, o: &'a Dictionary, key: &str) -> Option<&'a Dictionary> {
        self.object(str(o, key)?)
    }

    /// Every object of one isa, in the file's order: (id, object)
    pub fn of_isa<'a>(&'a self, isa: &'a str) -> impl Iterator<Item = (&'a str, &'a Dictionary)> + 'a {
        self.objects().into_iter().flatten().filter_map(move |(id, v)| v.as_dictionary().filter(|o| str(o, "isa") == Some(isa)).map(|o| (id.as_str(), o)))
    }
}

// NeXTSTEP bytes 0x80-0xFD as Unicode (CoreFoundation's table; 0xFE and 0xFF are not characters)
const NEXTSTEP_HIGH: &str = "\u{a0}\u{c0}\u{c1}\u{c2}\u{c3}\u{c4}\u{c5}\u{c7}\u{c8}\u{c9}\u{ca}\u{cb}\u{cc}\u{cd}\u{ce}\u{cf}\u{d0}\u{d1}\u{d2}\u{d3}\u{d4}\u{d5}\u{d6}\u{d9}\u{da}\u{db}\u{dc}\u{dd}\u{de}\u{b5}\u{d7}\u{f7}\u{a9}\u{a1}\u{a2}\u{a3}\u{2044}\u{a5}\u{192}\u{a7}\u{a4}\u{2019}\u{201c}\u{ab}\u{2039}\u{203a}\u{fb01}\u{fb02}\u{ae}\u{2013}\u{2020}\u{2021}\u{b7}\u{a6}\u{b6}\u{2022}\u{201a}\u{201e}\u{201d}\u{bb}\u{2026}\u{2030}\u{ac}\u{bf}\u{b9}\u{2cb}\u{b4}\u{2c6}\u{2dc}\u{af}\u{2d8}\u{2d9}\u{a8}\u{b2}\u{2da}\u{b8}\u{b3}\u{2dd}\u{2db}\u{2c7}\u{2014}\u{b1}\u{bc}\u{bd}\u{be}\u{e0}\u{e1}\u{e2}\u{e3}\u{e4}\u{e5}\u{e7}\u{e8}\u{e9}\u{ea}\u{eb}\u{ec}\u{c6}\u{ed}\u{aa}\u{ee}\u{ef}\u{f0}\u{f1}\u{141}\u{d8}\u{152}\u{ba}\u{f2}\u{f3}\u{f4}\u{f5}\u{f6}\u{e6}\u{f9}\u{fa}\u{fb}\u{131}\u{fc}\u{fd}\u{142}\u{f8}\u{153}\u{df}\u{fe}\u{ff}";

/// Decode UTF-8 (with optional BOM) or UTF-16LE/BE (with BOM) property list text.
fn decode_openstep_text(data: &[u8]) -> Result<String> {
    if let Some(rest) = data.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return std::str::from_utf8(rest).map(str::to_string).context("invalid UTF-8");
    }
    if let Some(rest) = data.strip_prefix(&[0xFE, 0xFF]) {
        if rest.len() % 2 != 0 {
            bail!("odd byte count in UTF-16BE property list");
        }
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return String::from_utf16(&units).context("invalid UTF-16BE");
    }
    if let Some(rest) = data.strip_prefix(&[0xFF, 0xFE]) {
        if rest.len() % 2 != 0 {
            bail!("odd byte count in UTF-16LE property list");
        }
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16(&units).context("invalid UTF-16LE");
    }
    std::str::from_utf8(data).map(str::to_string).context("invalid UTF-8")
}

/// Parses an OpenStep plist (a whole project.pbxproj, or one value)
pub fn parse(text: &str) -> Result<Value> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut p = Parser { s: text.as_bytes(), text, i: 0 };
    p.ws();
    let v = p.value()?;
    p.ws();
    Ok(v)
}

/// Parses an OpenStep / `.strings` property list from raw bytes (UTF-8 or UTF-16 with BOM),
/// supporting both braced `{...}` / `(...)` / `<hex>` / string roots and top-level braceless
/// `.strings` `key = value;` dictionaries, and verifying no trailing garbage remains.
pub fn parse_openstep(data: &[u8]) -> Result<Value> {
    let text = decode_openstep_text(data)?;
    let mut p = Parser { s: text.as_bytes(), text: &text, i: 0 };
    let had_comment = p.ws_had_comment();
    let Some(&first_byte) = p.s.get(p.i) else {
        if had_comment {
            return Ok(Value::Dictionary(Dictionary::new()));
        }
        return p.error("unexpected end of file");
    };
    if matches!(first_byte, b'{' | b'(' | b'<') {
        let v = p.value()?;
        p.ws();
        if p.i != p.s.len() {
            return p.error("unexpected trailing data");
        }
        return Ok(v);
    }
    let first = match p.value()? {
        Value::String(s) => s,
        _ => return p.error("expected string"),
    };
    p.ws();
    if p.i == p.s.len() {
        return Ok(Value::String(first));
    }
    if !matches!(p.s.get(p.i), Some(b'=' | b';')) {
        return p.error("unexpected trailing data");
    }
    let mut d = Dictionary::new();
    let mut pending_key = Some(first);
    loop {
        let k = match pending_key.take() {
            Some(k) => k,
            None => {
                p.ws();
                if p.i == p.s.len() {
                    return Ok(Value::Dictionary(d));
                }
                match p.value()? {
                    Value::String(s) => s,
                    _ => return p.error("a key must be a string"),
                }
            }
        };
        p.ws();
        match p.s.get(p.i) {
            Some(b'=') => {
                p.i += 1;
                let v = p.value()?;
                d.insert(k, v);
                p.ws();
                if p.s.get(p.i) == Some(&b';') {
                    p.i += 1;
                } else if p.i < p.s.len() {
                    return p.error("expected ; after value");
                }
            }
            Some(b';') => {
                p.i += 1;
                d.insert(k.clone(), Value::String(k));
            }
            _ => return p.error("expected = after key"),
        }
    }
}

struct Parser<'a> {
    s: &'a [u8],
    text: &'a str,
    i: usize,
}

impl Parser<'_> {
    fn error<T>(&self, msg: &str) -> Result<T> {
        let line = self.s[..self.i.min(self.s.len())].iter().filter(|&&c| c == b'\n').count() + 1;
        bail!("pbxproj line {line}: {msg}")
    }

    fn at(&self, p: &str) -> bool {
        self.s[self.i..].starts_with(p.as_bytes())
    }

    /// white space and comments
    fn ws(&mut self) {
        let _ = self.ws_had_comment();
    }

    fn ws_had_comment(&mut self) -> bool {
        let mut comment = false;
        while let Some(&c) = self.s.get(self.i) {
            if b" \t\r\n".contains(&c) {
                self.i += 1;
            } else if self.at("/*") {
                comment = true;
                self.i = find(self.s, self.i + 2, b"*/").map_or(self.s.len(), |e| e + 2);
            } else if self.at("//") {
                comment = true;
                self.i = find(self.s, self.i, b"\n").unwrap_or(self.s.len());
            } else {
                return comment;
            }
        }
        comment
    }

    fn value(&mut self) -> Result<Value> {
        self.ws();
        match self.s.get(self.i) {
            None => self.error("unexpected end of file"),
            Some(b'"') => self.quoted().map(Value::String),
            Some(b'{') => self.dict(),
            Some(b'(') => self.array(),
            Some(b'<') => self.data(),
            Some(_) => self.bare().map(Value::String),
        }
    }

    /// OpenStep `<hex data>` literal (even number of hex digits, optional ASCII whitespace)
    fn data(&mut self) -> Result<Value> {
        self.i += 1;
        let mut nibbles: Vec<u8> = Vec::new();
        while let Some(&c) = self.s.get(self.i) {
            self.i += 1;
            match c {
                b'>' => {
                    if nibbles.len() % 2 != 0 {
                        return self.error("odd number of hex digits in data");
                    }
                    let bytes = nibbles.chunks_exact(2).map(|pair| (pair[0] << 4) | pair[1]).collect();
                    return Ok(Value::Data(bytes));
                }
                b' ' | b'\t' | b'\r' | b'\n' => {}
                b'0'..=b'9' => nibbles.push(c - b'0'),
                b'a'..=b'f' => nibbles.push(c - b'a' + 10),
                b'A'..=b'F' => nibbles.push(c - b'A' + 10),
                _ => return self.error("invalid hex digit in data"),
            }
        }
        self.error("unterminated data")
    }

    /// A backslash escape at s[i..]: the character and its length. \n \t \r \a \b \f \v; \U and one to four hex
    /// digits (including UTF-16 surrogate pairs); one to three octal digits, a byte in the NeXTSTEP encoding; any
    /// other character stands for itself. Xcode writes shell scripts with \n and \t and other characters as \Uxxxx.
    fn escape(&self, i: usize) -> Result<(char, usize)> {
        let digits = |from: usize, max: usize, ok: fn(&u8) -> bool| self.s[from..].iter().take(max).take_while(|c| ok(c)).count();
        let e = self.s[i];
        if e == b'U' {
            let n = digits(i + 1, 4, u8::is_ascii_hexdigit);
            let v = u32::from_str_radix(&self.text[i + 1..i + 1 + n], 16).unwrap_or(0);
            if n > 0 && (0xD800..=0xDBFF).contains(&v) {
                let next = i + 1 + n;
                if self.s.get(next..next + 2) == Some(b"\\U") {
                    let n2 = digits(next + 2, 4, u8::is_ascii_hexdigit);
                    let low = u32::from_str_radix(&self.text[next + 2..next + 2 + n2], 16).unwrap_or(0);
                    if n2 > 0 && (0xDC00..=0xDFFF).contains(&low) {
                        let cp = 0x10000 + ((v - 0xD800) << 10) + (low - 0xDC00);
                        if let Some(c) = char::from_u32(cp) {
                            return Ok((c, 1 + n + 2 + n2));
                        }
                    }
                }
            }
            return match char::from_u32(v).filter(|_| n > 0 && v != 0) {
                Some(c) => Ok((c, 1 + n)),
                None => self.error("bad \\U escape"),
            };
        }
        let n = digits(i, 3, |c| (b'0'..=b'7').contains(c));
        if n > 0 {
            let b = u32::from_str_radix(&self.text[i..i + n], 8).unwrap_or(0);
            if b == 0 || b > 0xFD {
                return self.error("bad octal escape");
            }
            let c = if b < 0x80 { b as u8 as char } else { NEXTSTEP_HIGH.chars().nth(b as usize - 0x80).unwrap_or('\u{fffd}') };
            return Ok((c, n));
        }
        let c = match e {
            b'n' => '\n',
            b't' => '\t',
            b'r' => '\r',
            b'a' => '\x07',
            b'b' => '\x08',
            b'f' => '\x0c',
            b'v' => '\x0b',
            // (any other character: itself, a whole UTF-8 one)
            _ => return Ok(self.text[i..].chars().next().map(|c| (c, c.len_utf8())).unwrap_or(('\\', 1))),
        };
        Ok((c, 1))
    }

    fn quoted(&mut self) -> Result<String> {
        self.i += 1;
        let mut out = String::new();
        let mut run = self.i;
        while self.i < self.s.len() {
            match self.s[self.i] {
                b'\\' if self.i + 1 < self.s.len() => {
                    out.push_str(&self.text[run..self.i]);
                    let (c, n) = self.escape(self.i + 1)?;
                    out.push(c);
                    self.i += 1 + n;
                    run = self.i;
                }
                b'"' => {
                    out.push_str(&self.text[run..self.i]);
                    self.i += 1;
                    return Ok(out);
                }
                _ => self.i += 1,
            }
        }
        self.error("unterminated string")
    }

    fn dict(&mut self) -> Result<Value> {
        self.i += 1;
        let mut d = Dictionary::new();
        loop {
            self.ws();
            match self.s.get(self.i) {
                None => return self.error("unterminated dict"),
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::Dictionary(d));
                }
                _ => {}
            }
            let k = match self.value()? {
                Value::String(k) => k,
                _ => return self.error("a key must be a string"),
            };
            self.ws();
            if self.s.get(self.i) != Some(&b'=') {
                return self.error("expected = after key");
            }
            self.i += 1;
            let v = self.value()?;
            d.insert(k, v);
            self.ws();
            if self.s.get(self.i) == Some(&b';') {
                self.i += 1;
            }
        }
    }

    fn array(&mut self) -> Result<Value> {
        self.i += 1;
        let mut a = vec![];
        loop {
            self.ws();
            match self.s.get(self.i) {
                None => return self.error("unterminated array"),
                Some(b')') => {
                    self.i += 1;
                    return Ok(Value::Array(a));
                }
                _ => {}
            }
            a.push(self.value()?);
            self.ws();
            if self.s.get(self.i) == Some(&b',') {
                self.i += 1;
            }
        }
    }

    /// An unquoted token, up to white space or punctuation; preserves `$(VAR)` inside unquoted
    /// paths like `$(SRCROOT)/Foo` or `foo/$(BAR)` (darwinkit#35).
    fn bare(&mut self) -> Result<String> {
        let start = self.i;
        let mut var_depth: usize = 0;
        while let Some(&c) = self.s.get(self.i) {
            if c == b'$' && matches!(self.s.get(self.i + 1), Some(b'(')) {
                var_depth += 1;
                self.i += 2;
                continue;
            }
            if c == b')' && var_depth > 0 {
                var_depth -= 1;
                self.i += 1;
                continue;
            }
            if var_depth == 0
                && (b" \t\r\n".contains(&c)
                    || b"=;,\"{}()<>".contains(&c)
                    || c == b'/' && matches!(self.s.get(self.i + 1), Some(b'*' | b'/')))
            {
                break;
            }
            self.i += 1;
        }
        if self.i == start {
            return self.error(&format!("unexpected character {:?}", self.text[start..].chars().next().unwrap_or(' ')));
        }
        Ok(self.text[start..self.i].to_string())
    }
}

fn find(s: &[u8], from: usize, pat: &[u8]) -> Option<usize> {
    s.get(from..)?.windows(pat.len()).position(|w| w == pat).map(|p| p + from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> String {
        parse(s).unwrap().into_string().unwrap()
    }

    #[test]
    fn document() {
        let text = "// !$*UTF8*$!\n{\n\tarchiveVersion = 1;\n\tobjects = {\n\t\tABCDEF0123456789ABCDEF01 /* Project object */ = {\n\t\t\tisa = PBXProject;\n\t\t\tname = \"Demo App\";\n\t\t\ttargets = (ABCDEF0123456789ABCDEF02, );\n\t\t\tbuildConfigurationList = C1;\n\t\t};\n\t\tABCDEF0123456789ABCDEF02 = {isa = PBXNativeTarget; name = App; };\n\t\tC1 = {isa = XCConfigurationList; buildConfigurations = (D1, R1); };\n\t\tD1 = {isa = XCBuildConfiguration; name = Debug; buildSettings = {OTHER_LDFLAGS = \"$(inherited)\"; FOO = $(BAR); }; };\n\t\tR1 = {isa = XCBuildConfiguration; name = Release; };\n\t};\n\trootObject = ABCDEF0123456789ABCDEF01;\n\tobjectVersion = 56;\n}\n";
        let p = Pbxproj { doc: parse(text).unwrap().into_dictionary().unwrap() };
        let root = p.root().unwrap();
        assert_eq!((str(root, "isa"), str(root, "name")), (Some("PBXProject"), Some("Demo App")));
        assert_eq!(p.refs(root, "targets").iter().map(|(id, t)| (*id, str(t, "name").unwrap())).collect::<Vec<_>>(), [("ABCDEF0123456789ABCDEF02", "App")]);
        let cl = p.get(root, "buildConfigurationList").unwrap();
        assert_eq!(p.refs(cl, "buildConfigurations").iter().map(|(_, c)| str(c, "name").unwrap()).collect::<Vec<_>>(), ["Debug", "Release"]);
        let bs = p.object("D1").unwrap()["buildSettings"].as_dictionary().unwrap();
        assert_eq!((str(bs, "OTHER_LDFLAGS"), str(bs, "FOO")), (Some("$(inherited)"), Some("$(BAR)")));
        assert_eq!(str(&p.doc, "objectVersion"), Some("56")); // unquoted tokens stay strings
        assert_eq!(p.of_isa("XCBuildConfiguration").map(|(id, _)| id).collect::<Vec<_>>(), ["D1", "R1"]);
    }

    #[test]
    fn escapes() {
        // (each checked against CoreFoundation's old-style plist reader)
        assert_eq!(q(r#""a\nb""#), "a\nb");
        assert_eq!(q(r#""a\tb""#), "a\tb");
        assert_eq!(q(r#""set -e\n\"${PODS_ROOT}/x.sh\"\n""#), "set -e\n\"${PODS_ROOT}/x.sh\"\n");
        assert_eq!(q(r#""\U0041""#), "A");
        assert_eq!(q(r#""\U00e9t\U00e9""#), "été");
        assert_eq!(q(r#""\U41""#), "A");
        assert_eq!(q(r#""\U00411""#), "A1");
        assert_eq!(q(r#""\101\0101""#), "A\u{8}1");
        assert_eq!(q(r#""\251""#), "\u{2019}"); // NeXTSTEP 0xA9
        assert_eq!(q(r#""\q\é""#), "qé");
        assert_eq!(q("bare.token-1"), "bare.token-1");
        assert!(parse(r#""\U0000""#).is_err());
        assert!(parse(r#""\376""#).is_err());
        assert!(parse(r#""\000""#).is_err());
        assert!(parse("\"open").unwrap_err().to_string().contains("unterminated string"));
        assert!(parse("{a = b;\n c d}").unwrap_err().to_string().contains("line 2: expected ="));
    }

    #[test]
    fn openstep_strings_and_utf16_and_hex_data() {
        let src = "/* Localized metadata */\n// English\n\"CFBundleDisplayName\" = \"Parlor\";\n\"Greeting\" = \"Hi \\\"there\\\" \\U00e9 \\UD83D\\UDE00\";\nbare_key = (one, <de ad be ef>);\n\"SelfKey\";\n";
        let d = parse_openstep(src.as_bytes()).unwrap().into_dictionary().unwrap();
        assert_eq!(str(&d, "CFBundleDisplayName"), Some("Parlor"));
        assert_eq!(str(&d, "Greeting"), Some("Hi \"there\" é 😀"));
        assert_eq!(str(&d, "SelfKey"), Some("SelfKey"));
        let arr = d.get("bare_key").and_then(Value::as_array).unwrap();
        assert_eq!(arr[0].as_string(), Some("one"));
        assert_eq!(arr[1].as_data(), Some(&[0xde, 0xad, 0xbe, 0xef][..]));

        // UTF-16LE with BOM
        let mut utf16le = vec![0xFF, 0xFE];
        for u in "\"CFBundleDisplayName\" = \"Parlor\";\n".encode_utf16() {
            utf16le.extend_from_slice(&u.to_le_bytes());
        }
        let d_le = parse_openstep(&utf16le).unwrap().into_dictionary().unwrap();
        assert_eq!(str(&d_le, "CFBundleDisplayName"), Some("Parlor"));

        // UTF-16BE with BOM
        let mut utf16be = vec![0xFE, 0xFF];
        for u in "\"CFBundleDisplayName\" = \"Parlor\";\n".encode_utf16() {
            utf16be.extend_from_slice(&u.to_be_bytes());
        }
        let d_be = parse_openstep(&utf16be).unwrap().into_dictionary().unwrap();
        assert_eq!(str(&d_be, "CFBundleDisplayName"), Some("Parlor"));

        // Comments-only .strings -> empty dictionary
        let empty = parse_openstep(b"/* nothing yet */\n").unwrap().into_dictionary().unwrap();
        assert!(empty.is_empty());

        // Invalid inputs must fail
        assert!(parse_openstep(b"").is_err());
        assert!(parse_openstep(b"not a property list").is_err());
        assert!(parse_openstep(b"<?xml version=\"1.0\"?><broken").is_err());
        assert!(parse_openstep(b"<abc>").is_err());
        assert!(parse_openstep(b"{\"a\": }").is_err());
    }

    #[test]
    fn parses_utf8_and_utf16_bom_pbxproj() {
        let body = "// !$*UTF8*$!\n{\n\tarchiveVersion = 1;\n\tobjectVersion = 56;\n}\n";
        let with_bom = format!("\u{FEFF}{body}");
        let v = parse(&with_bom).unwrap().into_dictionary().unwrap();
        assert_eq!(str(&v, "objectVersion"), Some("56"));

        let tmp = std::env::temp_dir().join(format!("pbxproj-bom-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let utf8_bom_path = tmp.join("utf8_bom.pbxproj");
        let mut raw = vec![0xEF, 0xBB, 0xBF];
        raw.extend_from_slice(body.as_bytes());
        std::fs::write(&utf8_bom_path, &raw).unwrap();
        let parsed = read(&utf8_bom_path).unwrap();
        assert_eq!(str(&parsed.doc, "archiveVersion"), Some("1"));

        let utf16le_path = tmp.join("utf16le.pbxproj");
        let mut raw16 = vec![0xFF, 0xFE];
        for u in body.encode_utf16() {
            raw16.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&utf16le_path, &raw16).unwrap();
        let parsed16 = read(&utf16le_path).unwrap();
        assert_eq!(str(&parsed16.doc, "objectVersion"), Some("56"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parses_unquoted_dollar_var_paths() {
        let doc = parse("{ a = $(SRCROOT)/Foo; b = foo/$(BAR)/baz; }").unwrap();
        let d = doc.as_dictionary().unwrap();
        assert_eq!(str(d, "a"), Some("$(SRCROOT)/Foo"));
        assert_eq!(str(d, "b"), Some("foo/$(BAR)/baz"));
    }

    /// PBXPROJ_CORPUS=list.txt PBXPROJ_OUT=out.json: every file parsed, as JSON (the oracle against the fork's parser)
    #[test]
    #[ignore]
    fn corpus() {
        let (Ok(list), Ok(out)) = (std::env::var("PBXPROJ_CORPUS"), std::env::var("PBXPROJ_OUT")) else {
            return;
        };
        let mut m = serde_json::Map::new();
        for f in std::fs::read_to_string(list).unwrap().lines() {
            let v = match read(Path::new(f)) {
                Ok(p) => serde_json::to_string(&p.doc).unwrap(),
                Err(_) => "ERR".into(),
            };
            m.insert(f.into(), v.into());
        }
        std::fs::write(out, serde_json::to_string(&m).unwrap()).unwrap();
    }
}
