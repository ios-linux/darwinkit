//! Wave T (E15): FoundationModels `mmhost` `xpcwire.h`-compatible wire codec +
//! Swift `@Generable` GBNF grammar compiler & validator + fail-closed `llama.cpp` adapter.

use crate::backend::BackendProbe;
use crate::proto::SimmlStatus;

// ---------------------------------------------------------------------------------------------------------
// Exact `engine/host/mmhost/xpcwire.h` frame & XPC object wire codec

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XpcFrameKind {
    Message = b'M' as isize,
    Request = b'R' as isize,
    Reply = b'P' as isize,
    Error = b'E' as isize,
}

impl XpcFrameKind {
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            b'M' => Some(Self::Message),
            b'R' => Some(Self::Request),
            b'P' => Some(Self::Reply),
            b'E' => Some(Self::Error),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum XpcValue {
    Dict(Vec<(String, XpcValue)>),
    Array(Vec<XpcValue>),
    Str(String),
    Data(Vec<u8>),
    Int64(i64),
    Uint64(u64),
    Double(f64),
    Date(i64),
    Bool(bool),
    Uuid([u8; 16]),
    Null,
}

impl XpcValue {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Dict(entries) => {
                out.push(b'd');
                out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
                for (k, v) in entries {
                    out.extend_from_slice(&(k.len() as u32).to_le_bytes());
                    out.extend_from_slice(k.as_bytes());
                    v.encode(out);
                }
            }
            Self::Array(items) => {
                out.push(b'a');
                out.extend_from_slice(&(items.len() as u32).to_le_bytes());
                for v in items {
                    v.encode(out);
                }
            }
            Self::Str(s) => {
                out.push(b's');
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Self::Data(d) => {
                out.push(b'D');
                out.extend_from_slice(&(d.len() as u32).to_le_bytes());
                out.extend_from_slice(d);
            }
            Self::Int64(v) => {
                out.push(b'i');
                out.extend_from_slice(&v.to_le_bytes());
            }
            Self::Uint64(v) => {
                out.push(b'u');
                out.extend_from_slice(&v.to_le_bytes());
            }
            Self::Double(v) => {
                out.push(b'f');
                out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
            Self::Date(v) => {
                out.push(b't');
                out.extend_from_slice(&v.to_le_bytes());
            }
            Self::Bool(b) => {
                out.push(b'b');
                out.push(u8::from(*b));
            }
            Self::Uuid(u) => {
                out.push(b'U');
                out.extend_from_slice(u);
            }
            Self::Null => out.push(b'n'),
        }
    }

    pub fn decode(buf: &[u8], pos: &mut usize, depth: usize) -> Option<Self> {
        if depth > 64 || *pos >= buf.len() {
            return None;
        }
        let tag = buf[*pos];
        *pos += 1;
        let read_u32 = |p: &mut usize| -> Option<u32> {
            let end = p.checked_add(4)?;
            let slice = buf.get(*p..end)?;
            *p = end;
            Some(u32::from_le_bytes(slice.try_into().ok()?))
        };
        let read_u64 = |p: &mut usize| -> Option<u64> {
            let end = p.checked_add(8)?;
            let slice = buf.get(*p..end)?;
            *p = end;
            Some(u64::from_le_bytes(slice.try_into().ok()?))
        };
        match tag {
            b'd' => {
                let n = read_u32(pos)? as usize;
                let mut entries = Vec::with_capacity(n.min(256));
                for _ in 0..n {
                    let kl = read_u32(pos)? as usize;
                    let end = pos.checked_add(kl)?;
                    let k = std::str::from_utf8(buf.get(*pos..end)?).ok()?.to_string();
                    *pos = end;
                    let v = Self::decode(buf, pos, depth + 1)?;
                    entries.push((k, v));
                }
                Some(Self::Dict(entries))
            }
            b'a' => {
                let n = read_u32(pos)? as usize;
                let mut items = Vec::with_capacity(n.min(256));
                for _ in 0..n {
                    items.push(Self::decode(buf, pos, depth + 1)?);
                }
                Some(Self::Array(items))
            }
            b's' => {
                let n = read_u32(pos)? as usize;
                let end = pos.checked_add(n)?;
                let s = std::str::from_utf8(buf.get(*pos..end)?).ok()?.to_string();
                *pos = end;
                Some(Self::Str(s))
            }
            b'D' => {
                let n = read_u32(pos)? as usize;
                let end = pos.checked_add(n)?;
                let d = buf.get(*pos..end)?.to_vec();
                *pos = end;
                Some(Self::Data(d))
            }
            b'i' => Some(Self::Int64(read_u64(pos)? as i64)),
            b'u' => Some(Self::Uint64(read_u64(pos)?)),
            b'f' => Some(Self::Double(f64::from_bits(read_u64(pos)?))),
            b't' => Some(Self::Date(read_u64(pos)? as i64)),
            b'b' => {
                let b = *buf.get(*pos)?;
                *pos += 1;
                Some(Self::Bool(b != 0))
            }
            b'U' => {
                let end = pos.checked_add(16)?;
                let u: [u8; 16] = buf.get(*pos..end)?.try_into().ok()?;
                *pos = end;
                Some(Self::Uuid(u))
            }
            b'n' => Some(Self::Null),
            _ => None,
        }
    }
}

pub fn encode_xpc_frame(kind: XpcFrameKind, id: u64, obj: &XpcValue) -> Vec<u8> {
    let mut body = Vec::with_capacity(64);
    body.push(kind as u8);
    body.extend_from_slice(&id.to_le_bytes());
    obj.encode(&mut body);
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    frame
}

pub fn decode_xpc_frame(frame: &[u8]) -> Option<(XpcFrameKind, u64, XpcValue)> {
    if frame.len() < 13 {
        return None;
    }
    let len = u32::from_le_bytes(frame[0..4].try_into().ok()?) as usize;
    if len < 9 || 4usize.checked_add(len)? > frame.len() {
        return None;
    }
    let body = &frame[4..4 + len];
    let kind = XpcFrameKind::from_u8(body[0])?;
    let id = u64::from_le_bytes(body[1..9].try_into().ok()?);
    let mut pos = 9usize;
    let val = XpcValue::decode(body, &mut pos, 0)?;
    Some((kind, id, val))
}

// ---------------------------------------------------------------------------------------------------------
// Swift `@Generable` GBNF Grammar Compiler & Strict JSON Validator

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenerableType {
    String,
    Integer,
    Number,
    Boolean,
    Enum(Vec<String>),
    StringArray,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerableField {
    pub name: String,
    pub ty: GenerableType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerableSchema {
    pub struct_name: String,
    pub fields: Vec<GenerableField>,
}

impl GenerableSchema {
    /// Compiles a Swift `@Generable` struct schema into a `llama.cpp`-compatible GBNF grammar.
    pub fn compile_gbnf(&self) -> String {
        let mut g = String::new();
        g.push_str("# Auto-generated GBNF grammar for @Generable ");
        g.push_str(&self.struct_name);
        g.push('\n');
        g.push_str("root ::= \"{\" ws ");
        for (idx, field) in self.fields.iter().enumerate() {
            if idx > 0 {
                g.push_str(" \",\" ws ");
            }
            let rule = format!("field_{idx}");
            g.push_str(&format!("\"\\\"{}\\\"\" ws \":\" ws {rule}", field.name));
        }
        g.push_str(" ws \"}\"\n");
        for (idx, field) in self.fields.iter().enumerate() {
            let rhs = match &field.ty {
                GenerableType::String => "string".to_string(),
                GenerableType::Integer => "integer".to_string(),
                GenerableType::Number => "number".to_string(),
                GenerableType::Boolean => "boolean".to_string(),
                GenerableType::StringArray => "string-array".to_string(),
                GenerableType::Enum(variants) => {
                    let parts: Vec<String> = variants
                        .iter()
                        .map(|v| format!("\"\\\"{}\\\"\"", v.replace('"', "\\\"")))
                        .collect();
                    if parts.is_empty() {
                        "string".to_string()
                    } else {
                        format!("({})", parts.join(" | "))
                    }
                }
            };
            g.push_str(&format!("field_{idx} ::= {rhs}\n"));
        }
        g.push_str("ws ::= [ \\t\\n\\r]*\n");
        g.push_str("string ::= \"\\\"\" ([^\"\\\\\\x00-\\x1F] | \"\\\\\" [\"\\\\/bfnrt])* \"\\\"\"\n");
        g.push_str("integer ::= \"-\"? (\"0\" | [1-9] [0-9]*)\n");
        g.push_str("number ::= integer (\".\" [0-9]+)? ([eE] [+-]? [0-9]+)?\n");
        g.push_str("boolean ::= \"true\" | \"false\"\n");
        g.push_str("string-array ::= \"[\" ws (string (ws \",\" ws string)*)? ws \"]\"\n");
        g
    }

    /// Deterministically validates that a JSON object string matches this `@Generable` schema
    /// (exact field order/keys, strict value types, and enum membership).
    pub fn validate_json(&self, json: &str) -> Result<(), String> {
        let mut p = JsonCursor::new(json);
        p.skip_ws();
        p.expect_byte(b'{')?;
        for (idx, field) in self.fields.iter().enumerate() {
            p.skip_ws();
            if idx > 0 {
                p.expect_byte(b',')?;
                p.skip_ws();
            }
            let key = p.parse_string()?;
            if key != field.name {
                return Err(format!("expected key '{}', got '{}'", field.name, key));
            }
            p.skip_ws();
            p.expect_byte(b':')?;
            p.skip_ws();
            match &field.ty {
                GenerableType::String => {
                    let _ = p.parse_string()?;
                }
                GenerableType::Integer => p.parse_integer()?,
                GenerableType::Number => p.parse_number()?,
                GenerableType::Boolean => p.parse_bool()?,
                GenerableType::Enum(variants) => {
                    let s = p.parse_string()?;
                    if !variants.iter().any(|v| v == &s) {
                        return Err(format!("value '{}' not in enum {:?}", s, variants));
                    }
                }
                GenerableType::StringArray => {
                    p.expect_byte(b'[')?;
                    p.skip_ws();
                    if p.peek() != Some(b']') {
                        loop {
                            p.skip_ws();
                            let _ = p.parse_string()?;
                            p.skip_ws();
                            if p.peek() == Some(b',') {
                                p.pos += 1;
                            } else {
                                break;
                            }
                        }
                    }
                    p.expect_byte(b']')?;
                }
            }
        }
        p.skip_ws();
        p.expect_byte(b'}')?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err("trailing tokens after JSON object".into());
        }
        Ok(())
    }
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(s: &'a str) -> Self {
        Self { bytes: s.as_bytes(), pos: 0 }
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }
    fn expect_byte(&mut self, b: u8) -> Result<(), String> {
        if self.peek() == Some(b) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("expected '{}' at offset {}", b as char, self.pos))
        }
    }
    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while let Some(c) = self.peek() {
            if c == b'"' {
                let s = std::str::from_utf8(&self.bytes[chunk_start..self.pos])
                    .map_err(|_| "invalid UTF-8 in JSON string".to_string())?;
                out.push_str(s);
                self.pos += 1;
                return Ok(out);
            }
            if c == b'\\' {
                let s = std::str::from_utf8(&self.bytes[chunk_start..self.pos])
                    .map_err(|_| "invalid UTF-8 in JSON string".to_string())?;
                out.push_str(s);
                self.pos += 1;
                let esc = self.peek().ok_or_else(|| "unterminated escape".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => return Err(format!("unsupported escape \\{}", esc as char)),
                }
                chunk_start = self.pos;
            } else if c < 0x20 {
                return Err("unescaped control character in JSON string".into());
            } else {
                self.pos += 1;
            }
        }
        Err("unterminated JSON string".into())
    }
    fn parse_integer(&mut self) -> Result<(), String> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(format!("expected integer at offset {}", self.pos));
        }
        Ok(())
    }
    fn parse_number(&mut self) -> Result<(), String> {
        self.parse_integer()?;
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == start {
                return Err("expected fractional digits".into());
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == start {
                return Err("expected exponent digits".into());
            }
        }
        Ok(())
    }
    fn parse_bool(&mut self) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Ok(())
        } else if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Ok(())
        } else {
            Err(format!("expected boolean at offset {}", self.pos))
        }
    }
}

/// Fail-closed `mmhost` FoundationModels / `llama.cpp` adapter.
/// Checks for BOTH `libllama.so`/`llama.dll` AND `X86SIM_ML_GGUF_MODEL`; if absent, strictly returns
/// `Err(SimmlStatus::ErrModelNotReady)` matching Apple's `SystemLanguageModel.Availability.unavailable(.modelNotReady)`!
pub struct MmhostLlmAdapter {
    pub llama_available: bool,
    pub gguf_model_path: Option<String>,
}

impl MmhostLlmAdapter {
    pub fn from_probe(probe: &BackendProbe) -> Self {
        let model_path = std::env::var("X86SIM_ML_GGUF_MODEL")
            .ok()
            .filter(|s| !s.is_empty() && std::path::Path::new(s).is_file());
        Self { llama_available: probe.llama_cpp_available, gguf_model_path: model_path }
    }

    pub fn is_ready(&self) -> bool {
        self.llama_available && self.gguf_model_path.is_some()
    }

    pub fn generate_structured(
        &self,
        _prompt: &str,
        schema: Option<&GenerableSchema>,
    ) -> Result<String, SimmlStatus> {
        if !self.is_ready() {
            // Strictly fail closed: NEVER fabricate dummy LLM completions!
            return Err(SimmlStatus::ErrModelNotReady);
        }
        if let Some(s) = schema {
            let _gbnf = s.compile_gbnf();
        }
        // Full llama.cpp C-API generation requires an active GGUF model & loaded libllama handle;
        // fail closed until llama session initialization succeeds.
        Err(SimmlStatus::ErrModelNotReady)
    }
}
