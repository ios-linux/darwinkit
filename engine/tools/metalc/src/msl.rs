//! Tier-1 Metal Shading Language (MSL) lexer, parser, and Tier-2 feature classifier.

use crate::mtlb::ShaderStage;
use std::collections::HashMap;

/// Compilation error distinguishing I/O/invalid input from unsupported Tier-2 Metal features that
/// must fall back cleanly (CLI exit code 42) to Apple's `metal` toolchain / pooled `metal-worker`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileError {
    Tier2Required { feature: String, reason: String },
    ParseError(String),
    EmitError(String),
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tier2Required { feature, reason } => {
                write!(f, "tier-2 Metal fallback required ({feature}): {reason}")
            }
            Self::ParseError(msg) => write!(f, "MSL parse error: {msg}"),
            Self::EmitError(msg) => write!(f, "SPIR-V emit error: {msg}"),
        }
    }
}

impl std::error::Error for CompileError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarKind {
    Float,
    Half,
    Int,
    UInt,
    Bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MslType {
    Void,
    Scalar(ScalarKind),
    Vector(ScalarKind, u8),
    Texture2D { elem: ScalarKind, write: bool },
    Sampler,
    Struct(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrSpace {
    None,
    Device,
    Constant,
    Thread,
    Threadgroup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attr {
    Buffer(u32),
    Texture(u32),
    Sampler(u32),
    Attribute(u32),
    Color(u32),
    Position,
    StageIn,
    VertexId,
    InstanceId,
    ThreadPositionInGrid,
    ThreadPositionInThreadgroup,
    ThreadgroupPositionInGrid,
    ThreadsPerThreadgroup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructField {
    pub name: String,
    pub ty: MslType,
    pub attr: Option<Attr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructDef {
    pub name: String,
    pub fields: Vec<StructField>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub addr_space: AddrSpace,
    pub is_const: bool,
    pub is_ptr_or_ref: bool,
    pub ty: MslType,
    pub attr: Option<Attr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Ident(String),
    FloatLit(f32),
    IntLit(i64),
    BoolLit(bool),
    Member { base: Box<Expr>, field: String },
    Index { base: Box<Expr>, index: Box<Expr> },
    Call { callee: String, args: Vec<Expr> },
    MethodCall { receiver: Box<Expr>, method: String, args: Vec<Expr> },
    Unary { op: char, rhs: Box<Expr> },
    Binary { op: BinOp, lhs: Box<Expr>, rhs: Box<Expr> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    BitAnd,
    BitOr,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    VarDecl { ty: MslType, name: String, init: Option<Expr> },
    Assign { target: Expr, value: Expr },
    If { cond: Expr, then_branch: Vec<Stmt>, else_branch: Vec<Stmt> },
    Return(Option<Expr>),
    ExprStmt(Expr),
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntryPoint {
    pub name: String,
    pub stage: ShaderStage,
    pub return_type: MslType,
    pub params: Vec<Param>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MslModule {
    pub structs: HashMap<String, StructDef>,
    pub entries: Vec<EntryPoint>,
}

/// Scans raw MSL source for Metal features unsupported by the Tier-1 SPIR-V frontend, returning
/// `CompileError::Tier2Required` so `darwinkit-metalc` exits 42 and triggers Tier-2 Apple `metal`.
pub fn detect_tier2_features(source: &str) -> Result<(), CompileError> {
    let cleaned = strip_comments(source);
    let substring_checks: &[(&str, &str)] = &[
        ("[[function_constant(", "function constants require Tier-2 AIR specialization"),
        ("[[stitchable]]", "stitchable visible functions require Tier-2 Metal"),
        ("[[visible]]", "visible function tables require Tier-2 Metal"),
        ("[[intersection", "raytracing intersection functions require Tier-2 Metal"),
        ("[[threadgroup(", "threadgroup memory bindings require Tier-2 Metal"),
        ("raytracing::", "Metal raytracing requires Tier-2 Metal"),
        ("acceleration_structure", "raytracing acceleration structures require Tier-2 Metal"),
        ("indirect_command_buffer", "indirect command buffers require Tier-2 Metal"),
        ("simdgroup_matrix", "simdgroup matrix ops require Tier-2 Metal"),
        ("threadgroup_barrier(", "threadgroup shared-memory barriers require Tier-2 Metal"),
        ("&&", "short-circuit logical && requires Tier-2 Metal"),
        ("||", "short-circuit logical || requires Tier-2 Metal"),
        ("+=", "compound assignment += requires Tier-2 Metal"),
        ("-=", "compound assignment -= requires Tier-2 Metal"),
        ("*=", "compound assignment *= requires Tier-2 Metal"),
        ("/=", "compound assignment /= requires Tier-2 Metal"),
        ("++", "increment operator ++ requires Tier-2 Metal"),
        ("--", "decrement operator -- requires Tier-2 Metal"),
        ("<<", "bit-shift operator << requires Tier-2 Metal"),
        (">>", "bit-shift operator >> requires Tier-2 Metal"),
        ("?", "ternary operator ?: requires Tier-2 Metal"),
        ("^", "bitwise xor operator ^ requires Tier-2 Metal"),
        ("~", "bitwise not operator ~ requires Tier-2 Metal"),
        ("#ifdef", "conditional preprocessor #ifdef requires Tier-2 Metal"),
        ("#ifndef", "conditional preprocessor #ifndef requires Tier-2 Metal"),
        ("#if ", "conditional preprocessor #if requires Tier-2 Metal"),
        ("#if(", "conditional preprocessor #if requires Tier-2 Metal"),
    ];
    for (needle, reason) in substring_checks {
        if cleaned.contains(needle) {
            return Err(CompileError::Tier2Required {
                feature: needle.trim().to_string(),
                reason: (*reason).to_string(),
            });
        }
    }

    // Word-boundary checks avoid false positives on identifiers like `vertex_mesh` or `game_object`.
    let word_checks: &[(&str, &str)] = &[
        ("mesh", "'mesh' shader stage requires Tier-2 Metal"),
        ("object", "'object' shader stage requires Tier-2 Metal"),
        ("intersection", "'intersection' shader stage requires Tier-2 Metal"),
        ("visible", "'visible' shader stage requires Tier-2 Metal"),
        ("for", "for-loops require Tier-2 Metal"),
        ("while", "while-loops require Tier-2 Metal"),
        ("do", "do-while loops require Tier-2 Metal"),
        ("switch", "switch statements require Tier-2 Metal"),
        ("float2x2", "matrix types require Tier-2 Metal"),
        ("float3x3", "matrix types require Tier-2 Metal"),
        ("float4x4", "matrix types require Tier-2 Metal"),
        ("half2x2", "matrix types require Tier-2 Metal"),
        ("half3x3", "matrix types require Tier-2 Metal"),
        ("half4x4", "matrix types require Tier-2 Metal"),
        ("texture1d", "texture1d requires Tier-2 Metal"),
        ("texture3d", "texture3d requires Tier-2 Metal"),
        ("texturecube", "texturecube requires Tier-2 Metal"),
        ("texture2d_array", "texture2d_array requires Tier-2 Metal"),
        ("depth2d", "depth2d requires Tier-2 Metal"),
        ("atomic_uint", "atomics require Tier-2 Metal"),
        ("atomic_int", "atomics require Tier-2 Metal"),
        ("ushort", "16-bit integer types require Tier-2 Metal"),
        ("short", "16-bit integer types require Tier-2 Metal"),
        ("uchar", "8-bit integer types require Tier-2 Metal"),
        ("char", "8-bit integer types require Tier-2 Metal"),
        ("constexpr", "constexpr declarations require Tier-2 Metal"),
        ("template", "C++ templates require Tier-2 Metal"),
    ];
    for (kw, reason) in word_checks {
        if has_word(&cleaned, kw) {
            // For `mesh` and `object`, only treat them as shader stage qualifiers when not used as
            // ordinary parameter/variable names followed by `.`/`;`/`)`/`,`/`=`/`[`.
            if (*kw == "mesh" || *kw == "object") && !has_stage_qualifier(&cleaned, kw) {
                continue;
            }
            return Err(CompileError::Tier2Required {
                feature: (*kw).to_string(),
                reason: (*reason).to_string(),
            });
        }
    }
    Ok(())
}

fn has_stage_qualifier(text: &str, kw: &str) -> bool {
    let bytes = text.as_bytes();
    let klen = kw.len();
    let mut start = 0;
    while let Some(rel) = text[start..].find(kw) {
        let i = start + rel;
        let end = i + klen;
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let next_ok = end < bytes.len() && bytes[end].is_ascii_whitespace();
        if prev_ok && next_ok {
            // Stage qualifier is followed by a return type or `[[...]]` attribute (identifier or `[`).
            let after = text[end..].trim_start();
            if after.starts_with('[')
                || after
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            {
                return true;
            }
        }
        start = i + 1;
    }
    false
}

fn has_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let wlen = word.len();
    let mut start = 0;
    while let Some(rel) = text[start..].find(word) {
        let i = start + rel;
        let end = i + wlen;
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let next_ok = end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if prev_ok && next_ok {
            return true;
        }
        start = i + 1;
    }
    false
}

/// UTF-8 safe stripping of `//` line comments and `/* ... */` block comments while preserving line breaks.
pub fn strip_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            }
        } else {
            // Advance by one valid UTF-8 scalar value to preserve non-ASCII text intact.
            let ch = src[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Minimal preprocessor handling `#define NAME VALUE`, skipping `#include`/`#pragma`, and
/// applying simple command-line `-D KEY=VALUE` defines.
pub fn preprocess_msl(src: &str, defines: &[(String, String)]) -> String {
    let no_comments = strip_comments(src);
    let mut macro_map: HashMap<String, String> = HashMap::new();
    for (k, v) in defines {
        macro_map.insert(k.clone(), v.clone());
    }
    let mut lines = Vec::new();
    for raw_line in no_comments.lines() {
        let trimmed = raw_line.trim();
        if let Some(rest) = trimmed.strip_prefix("#define ") {
            let mut parts = rest.trim().splitn(2, char::is_whitespace);
            if let Some(name) = parts.next() {
                if !name.contains('(') {
                    let val = parts.next().unwrap_or("1").trim().to_string();
                    macro_map.insert(name.to_string(), val);
                }
            }
            continue;
        }
        if trimmed.starts_with('#') {
            continue;
        }
        let mut line = raw_line.to_string();
        for (k, v) in &macro_map {
            if !k.is_empty() && line.contains(k.as_str()) {
                line = replace_ident(&line, k, v);
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn replace_ident(line: &str, ident: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_alphabetic() || chars[i] == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if word == ident {
                out.push_str(replacement);
            } else {
                out.push_str(&word);
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String),
    Number(String),
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LAngle,
    RAngle,
    Comma,
    Semi,
    Colon,
    DoubleColon,
    Dot,
    Star,
    Amp,
    Plus,
    Minus,
    Slash,
    Pipe,
    Eq,
    EqEq,
    BangEq,
    Le,
    Ge,
    Bang,
}

fn tokenize(src: &str) -> Result<Vec<Token>, CompileError> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Token::Ident(src[start..i].to_string()));
            continue;
        }
        if b.is_ascii_digit() || (b == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                // Scientific notation exponent sign (e.g. `1e-5f`, `1.0E+3`).
                if matches!(bytes[i], b'e' | b'E')
                    && i + 1 < bytes.len()
                    && matches!(bytes[i + 1], b'+' | b'-')
                {
                    i += 2;
                    continue;
                }
                i += 1;
            }
            let raw = &src[start..i];
            if raw.starts_with("0x")
                || raw.starts_with("0X")
                || raw.contains('e')
                || raw.contains('E')
            {
                return Err(CompileError::Tier2Required {
                    feature: format!("literal '{raw}'"),
                    reason: "hex/scientific numeric literals require Tier-2 Metal".into(),
                });
            }
            out.push(Token::Number(raw.to_string()));
            continue;
        }
        let next = bytes.get(i + 1).copied();
        match (b, next) {
            (b':', Some(b':')) => {
                out.push(Token::DoubleColon);
                i += 2;
            }
            (b'=', Some(b'=')) => {
                out.push(Token::EqEq);
                i += 2;
            }
            (b'!', Some(b'=')) => {
                out.push(Token::BangEq);
                i += 2;
            }
            (b'<', Some(b'=')) => {
                out.push(Token::Le);
                i += 2;
            }
            (b'>', Some(b'=')) => {
                out.push(Token::Ge);
                i += 2;
            }
            (b'{', _) => { out.push(Token::LBrace); i += 1; }
            (b'}', _) => { out.push(Token::RBrace); i += 1; }
            (b'(', _) => { out.push(Token::LParen); i += 1; }
            (b')', _) => { out.push(Token::RParen); i += 1; }
            (b'[', _) => { out.push(Token::LBracket); i += 1; }
            (b']', _) => { out.push(Token::RBracket); i += 1; }
            (b'<', _) => { out.push(Token::LAngle); i += 1; }
            (b'>', _) => { out.push(Token::RAngle); i += 1; }
            (b',', _) => { out.push(Token::Comma); i += 1; }
            (b';', _) => { out.push(Token::Semi); i += 1; }
            (b':', _) => { out.push(Token::Colon); i += 1; }
            (b'.', _) => { out.push(Token::Dot); i += 1; }
            (b'*', _) => { out.push(Token::Star); i += 1; }
            (b'&', _) => { out.push(Token::Amp); i += 1; }
            (b'+', _) => { out.push(Token::Plus); i += 1; }
            (b'-', _) => { out.push(Token::Minus); i += 1; }
            (b'/', _) => { out.push(Token::Slash); i += 1; }
            (b'|', _) => { out.push(Token::Pipe); i += 1; }
            (b'=', _) => { out.push(Token::Eq); i += 1; }
            (b'!', _) => { out.push(Token::Bang); i += 1; }
            _ => {
                let ch = src[i..].chars().next().unwrap();
                return Err(CompileError::Tier2Required {
                    feature: format!("token '{ch}'"),
                    reason: format!("unsupported MSL syntax token '{ch}' requires Tier-2 Metal"),
                });
            }
        }
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    structs: HashMap<String, StructDef>,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            pos: 0,
            structs: HashMap::new(),
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, expected: &Token) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &Token) -> Result<(), CompileError> {
        if self.eat(expected) {
            Ok(())
        } else {
            Err(CompileError::Tier2Required {
                feature: format!("syntax near {:?}", self.peek()),
                reason: format!("expected {:?}, found {:?} (unsupported Tier-1 syntax)", expected, self.peek()),
            })
        }
    }

    fn expect_ident(&mut self) -> Result<String, CompileError> {
        match self.next() {
            Some(Token::Ident(s)) => Ok(s),
            other => Err(CompileError::Tier2Required {
                feature: format!("token {other:?}"),
                reason: format!("expected identifier, found {other:?}"),
            }),
        }
    }

    fn parse_module(&mut self) -> Result<MslModule, CompileError> {
        let mut entries = Vec::new();
        while let Some(tok) = self.peek().cloned() {
            match tok {
                Token::Ident(ref kw) if kw == "using" => {
                    while let Some(t) = self.next() {
                        if t == Token::Semi {
                            break;
                        }
                    }
                }
                Token::Ident(ref kw) if kw == "struct" => {
                    let sdef = self.parse_struct()?;
                    self.structs.insert(sdef.name.clone(), sdef);
                }
                Token::Ident(ref kw) if matches!(kw.as_str(), "vertex" | "fragment" | "kernel") => {
                    let stage = match kw.as_str() {
                        "vertex" => ShaderStage::Vertex,
                        "fragment" => ShaderStage::Fragment,
                        _ => ShaderStage::Compute,
                    };
                    self.pos += 1;
                    entries.push(self.parse_entry_point(stage)?);
                }
                Token::Semi => {
                    self.pos += 1;
                }
                other => {
                    // Top-level helper functions, global constants, typedefs, enums, etc. -> Tier-2 fallback.
                    return Err(CompileError::Tier2Required {
                        feature: format!("top-level declaration {other:?}"),
                        reason: "non-entry top-level MSL declarations/helpers require Tier-2 Metal".into(),
                    });
                }
            }
        }
        if entries.is_empty() {
            return Err(CompileError::Tier2Required {
                feature: "empty entry points".into(),
                reason: "no Tier-1 Metal entry-point functions (vertex/fragment/kernel) found".into(),
            });
        }
        Ok(MslModule {
            structs: self.structs.clone(),
            entries,
        })
    }

    fn parse_struct(&mut self) -> Result<StructDef, CompileError> {
        self.pos += 1; // consume 'struct'
        let name = self.expect_ident()?;
        self.expect(&Token::LBrace)?;
        let mut fields = Vec::new();
        while self.peek() != Some(&Token::RBrace) && self.peek().is_some() {
            if matches!(
                self.peek(),
                Some(Token::Ident(s)) if matches!(s.as_str(), "device" | "constant" | "threadgroup")
            ) {
                return Err(CompileError::Tier2Required {
                    feature: "struct device pointer".into(),
                    reason: format!("struct '{name}' contains address-space pointer field (gpuAddress)"),
                });
            }
            let ty = self.parse_type()?;
            if self.eat(&Token::Star) {
                return Err(CompileError::Tier2Required {
                    feature: "struct pointer".into(),
                    reason: format!("struct '{name}' contains pointer field"),
                });
            }
            let fname = self.expect_ident()?;
            if self.peek() == Some(&Token::LBracket) && self.peek_at(1) != Some(&Token::LBracket) {
                return Err(CompileError::Tier2Required {
                    feature: "struct fixed array".into(),
                    reason: format!("struct '{name}' field '{fname}' uses fixed-size array"),
                });
            }
            let attr = self.parse_optional_attr()?;
            self.expect(&Token::Semi)?;
            fields.push(StructField {
                name: fname,
                ty,
                attr,
            });
        }
        self.expect(&Token::RBrace)?;
        self.eat(&Token::Semi);
        Ok(StructDef { name, fields })
    }

    fn parse_entry_point(&mut self, stage: ShaderStage) -> Result<EntryPoint, CompileError> {
        let return_type = self.parse_type()?;
        let name = self.expect_ident()?;
        self.expect(&Token::LParen)?;
        let mut params = Vec::new();
        while self.peek() != Some(&Token::RParen) && self.peek().is_some() {
            params.push(self.parse_param()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        let _ = self.parse_optional_attr()?;
        let body = self.parse_block()?;
        Ok(EntryPoint {
            name,
            stage,
            return_type,
            params,
            body,
        })
    }

    fn parse_param(&mut self) -> Result<Param, CompileError> {
        let mut addr_space = AddrSpace::None;
        let mut is_const = false;
        loop {
            match self.peek() {
                Some(Token::Ident(s)) if s == "device" => {
                    addr_space = AddrSpace::Device;
                    self.pos += 1;
                }
                Some(Token::Ident(s)) if s == "constant" => {
                    addr_space = AddrSpace::Constant;
                    self.pos += 1;
                }
                Some(Token::Ident(s)) if s == "thread" => {
                    addr_space = AddrSpace::Thread;
                    self.pos += 1;
                }
                Some(Token::Ident(s)) if s == "threadgroup" => {
                    addr_space = AddrSpace::Threadgroup;
                    self.pos += 1;
                }
                Some(Token::Ident(s)) if s == "const" => {
                    is_const = true;
                    self.pos += 1;
                }
                _ => break,
            }
        }
        let ty = self.parse_type()?;
        let mut is_ptr_or_ref = false;
        while matches!(self.peek(), Some(Token::Star | Token::Amp)) {
            is_ptr_or_ref = true;
            self.pos += 1;
        }
        let name = self.expect_ident()?;
        let attr = self.parse_optional_attr()?;
        Ok(Param {
            name,
            addr_space,
            is_const,
            is_ptr_or_ref,
            ty,
            attr,
        })
    }

    fn parse_type(&mut self) -> Result<MslType, CompileError> {
        if matches!(self.peek(), Some(Token::Ident(s)) if s == "const") {
            self.pos += 1;
        }
        let mut name = self.expect_ident()?;
        if name == "metal" && self.eat(&Token::DoubleColon) {
            name = self.expect_ident()?;
        }
        if name == "texture2d" {
            self.expect(&Token::LAngle)?;
            let elem_ty = self.parse_type()?;
            let elem = match elem_ty {
                MslType::Scalar(s) => s,
                _ => {
                    return Err(CompileError::Tier2Required {
                        feature: "texture2d element type".into(),
                        reason: "non-scalar texture2d element type requires Tier-2 Metal".into(),
                    })
                }
            };
            let mut write = false;
            if self.eat(&Token::Comma) {
                let first = self.expect_ident()?;
                let mode = if first == "access" && self.eat(&Token::DoubleColon) {
                    self.expect_ident()?
                } else {
                    first
                };
                write = mode == "write" || mode == "read_write";
            }
            self.expect(&Token::RAngle)?;
            return Ok(MslType::Texture2D { elem, write });
        }
        if name == "sampler" {
            return Ok(MslType::Sampler);
        }
        if let Some(ty) = parse_builtin_type(&name) {
            return Ok(ty);
        }
        if self.structs.contains_key(&name) {
            return Ok(MslType::Struct(name));
        }
        Err(CompileError::Tier2Required {
            feature: format!("type '{name}'"),
            reason: format!("unsupported MSL type '{name}' requires Tier-2 Metal"),
        })
    }

    fn parse_optional_attr(&mut self) -> Result<Option<Attr>, CompileError> {
        if self.peek() != Some(&Token::LBracket) || self.peek_at(1) != Some(&Token::LBracket) {
            return Ok(None);
        }
        self.pos += 2; // [[
        let attr_name = self.expect_ident()?;
        let index = if self.eat(&Token::LParen) {
            let num = match self.next() {
                Some(Token::Number(n)) => n.parse::<u32>().map_err(|e| {
                    CompileError::Tier2Required {
                        feature: format!("attr index '{n}'"),
                        reason: format!("non-integer attribute index: {e}"),
                    }
                })?,
                other => {
                    return Err(CompileError::Tier2Required {
                        feature: format!("attr arg {other:?}"),
                        reason: "non-literal attribute argument requires Tier-2 Metal".into(),
                    })
                }
            };
            self.expect(&Token::RParen)?;
            Some(num)
        } else {
            None
        };
        self.expect(&Token::RBracket)?;
        self.expect(&Token::RBracket)?;

        let attr = match attr_name.as_str() {
            "buffer" => Attr::Buffer(index.unwrap_or(0)),
            "texture" => Attr::Texture(index.unwrap_or(0)),
            "sampler" => Attr::Sampler(index.unwrap_or(0)),
            "attribute" => Attr::Attribute(index.unwrap_or(0)),
            "color" => Attr::Color(index.unwrap_or(0)),
            "position" => Attr::Position,
            "stage_in" => Attr::StageIn,
            "vertex_id" => Attr::VertexId,
            "instance_id" => Attr::InstanceId,
            "thread_position_in_grid" => Attr::ThreadPositionInGrid,
            "thread_position_in_threadgroup" => Attr::ThreadPositionInThreadgroup,
            "threadgroup_position_in_grid" => Attr::ThreadgroupPositionInGrid,
            "threads_per_threadgroup" => Attr::ThreadsPerThreadgroup,
            other => {
                return Err(CompileError::Tier2Required {
                    feature: format!("[[{other}]]"),
                    reason: format!("attribute '[[{other}]]' requires Tier-2 Metal"),
                })
            }
        };
        Ok(Some(attr))
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, CompileError> {
        self.expect(&Token::LBrace)?;
        let mut stmts = Vec::new();
        while self.peek() != Some(&Token::RBrace) && self.peek().is_some() {
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&Token::RBrace)?;
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, CompileError> {
        match self.peek() {
            Some(Token::Ident(kw)) if kw == "return" => {
                self.pos += 1;
                if self.eat(&Token::Semi) {
                    return Ok(Stmt::Return(None));
                }
                let expr = self.parse_expr()?;
                self.expect(&Token::Semi)?;
                Ok(Stmt::Return(Some(expr)))
            }
            Some(Token::Ident(kw)) if kw == "if" => {
                self.pos += 1;
                self.expect(&Token::LParen)?;
                let cond = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                let then_branch = if self.peek() == Some(&Token::LBrace) {
                    self.parse_block()?
                } else {
                    vec![self.parse_stmt()?]
                };
                let else_branch = if matches!(self.peek(), Some(Token::Ident(e)) if e == "else") {
                    self.pos += 1;
                    if self.peek() == Some(&Token::LBrace) {
                        self.parse_block()?
                    } else {
                        vec![self.parse_stmt()?]
                    }
                } else {
                    Vec::new()
                };
                Ok(Stmt::If {
                    cond,
                    then_branch,
                    else_branch,
                })
            }
            Some(Token::Ident(kw)) if self.looks_like_var_decl(kw) => {
                let ty = self.parse_type()?;
                let name = self.expect_ident()?;
                let init = if self.eat(&Token::Eq) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.expect(&Token::Semi)?;
                Ok(Stmt::VarDecl { ty, name, init })
            }
            _ => {
                let lhs = self.parse_expr()?;
                if self.eat(&Token::Eq) {
                    let value = self.parse_expr()?;
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::Assign { target: lhs, value })
                } else {
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::ExprStmt(lhs))
                }
            }
        }
    }

    fn looks_like_var_decl(&self, kw: &str) -> bool {
        if kw == "const" {
            return true;
        }
        let is_type = parse_builtin_type(kw).is_some() || self.structs.contains_key(kw);
        is_type && matches!(self.peek_at(1), Some(Token::Ident(_)))
    }

    fn parse_expr(&mut self) -> Result<Expr, CompileError> {
        self.parse_bitor()
    }

    fn parse_bitor(&mut self) -> Result<Expr, CompileError> {
        let mut lhs = self.parse_bitand()?;
        while self.eat(&Token::Pipe) {
            let rhs = self.parse_bitand()?;
            lhs = Expr::Binary {
                op: BinOp::BitOr,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_bitand(&mut self) -> Result<Expr, CompileError> {
        let mut lhs = self.parse_eq()?;
        while self.eat(&Token::Amp) {
            let rhs = self.parse_eq()?;
            lhs = Expr::Binary {
                op: BinOp::BitAnd,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_eq(&mut self) -> Result<Expr, CompileError> {
        let mut lhs = self.parse_rel()?;
        loop {
            let op = match self.peek() {
                Some(Token::EqEq) => BinOp::Eq,
                Some(Token::BangEq) => BinOp::Ne,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_rel()?;
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_rel(&mut self) -> Result<Expr, CompileError> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek() {
                Some(Token::LAngle) => BinOp::Lt,
                Some(Token::Le) => BinOp::Le,
                Some(Token::RAngle) => BinOp::Gt,
                Some(Token::Ge) => BinOp::Ge,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_add()?;
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr, CompileError> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek() {
                Some(Token::Plus) => BinOp::Add,
                Some(Token::Minus) => BinOp::Sub,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, CompileError> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Some(Token::Star) => BinOp::Mul,
                Some(Token::Slash) => BinOp::Div,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_unary()?;
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, CompileError> {
        match self.peek() {
            Some(Token::Minus) => {
                self.pos += 1;
                Ok(Expr::Unary {
                    op: '-',
                    rhs: Box::new(self.parse_unary()?),
                })
            }
            Some(Token::Bang) => {
                self.pos += 1;
                Ok(Expr::Unary {
                    op: '!',
                    rhs: Box::new(self.parse_unary()?),
                })
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, CompileError> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.eat(&Token::Dot) {
                let field = self.expect_ident()?;
                if self.eat(&Token::LParen) {
                    let args = self.parse_arg_list()?;
                    expr = Expr::MethodCall {
                        receiver: Box::new(expr),
                        method: field,
                        args,
                    };
                } else {
                    expr = Expr::Member {
                        base: Box::new(expr),
                        field,
                    };
                }
            } else if self.eat(&Token::LBracket) {
                let idx = self.parse_expr()?;
                self.expect(&Token::RBracket)?;
                expr = Expr::Index {
                    base: Box::new(expr),
                    index: Box::new(idx),
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_arg_list(&mut self) -> Result<Vec<Expr>, CompileError> {
        let mut args = Vec::new();
        while self.peek() != Some(&Token::RParen) && self.peek().is_some() {
            args.push(self.parse_expr()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<Expr, CompileError> {
        match self.next() {
            Some(Token::Ident(name)) => {
                if name == "true" {
                    return Ok(Expr::BoolLit(true));
                }
                if name == "false" {
                    return Ok(Expr::BoolLit(false));
                }
                if self.eat(&Token::LParen) {
                    let args = self.parse_arg_list()?;
                    Ok(Expr::Call { callee: name, args })
                } else {
                    Ok(Expr::Ident(name))
                }
            }
            Some(Token::Number(raw)) => {
                let trimmed = raw.trim_end_matches(['f', 'F', 'u', 'U', 'h', 'H']);
                if trimmed.contains('.') {
                    let v = trimmed.parse::<f32>().map_err(|e| {
                        CompileError::Tier2Required {
                            feature: format!("float literal '{raw}'"),
                            reason: format!("unsupported float literal syntax: {e}"),
                        }
                    })?;
                    Ok(Expr::FloatLit(v))
                } else {
                    let v = trimmed.parse::<i64>().map_err(|e| {
                        CompileError::Tier2Required {
                            feature: format!("int literal '{raw}'"),
                            reason: format!("unsupported int literal syntax: {e}"),
                        }
                    })?;
                    Ok(Expr::IntLit(v))
                }
            }
            Some(Token::LParen) => {
                let e = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            other => Err(CompileError::Tier2Required {
                feature: format!("expression {other:?}"),
                reason: format!("unsupported MSL expression token {other:?} requires Tier-2 Metal"),
            }),
        }
    }
}

pub fn parse_builtin_type(name: &str) -> Option<MslType> {
    Some(match name {
        "void" => MslType::Void,
        "float" => MslType::Scalar(ScalarKind::Float),
        "float2" => MslType::Vector(ScalarKind::Float, 2),
        "float3" => MslType::Vector(ScalarKind::Float, 3),
        "float4" => MslType::Vector(ScalarKind::Float, 4),
        "half" => MslType::Scalar(ScalarKind::Half),
        "half2" => MslType::Vector(ScalarKind::Half, 2),
        "half3" => MslType::Vector(ScalarKind::Half, 3),
        "half4" => MslType::Vector(ScalarKind::Half, 4),
        "int" => MslType::Scalar(ScalarKind::Int),
        "int2" => MslType::Vector(ScalarKind::Int, 2),
        "int3" => MslType::Vector(ScalarKind::Int, 3),
        "int4" => MslType::Vector(ScalarKind::Int, 4),
        "uint" => MslType::Scalar(ScalarKind::UInt),
        "uint2" => MslType::Vector(ScalarKind::UInt, 2),
        "uint3" => MslType::Vector(ScalarKind::UInt, 3),
        "uint4" => MslType::Vector(ScalarKind::UInt, 4),
        "bool" => MslType::Scalar(ScalarKind::Bool),
        _ => return None,
    })
}

/// Parses an MSL source file into a typed Tier-1 `MslModule`, returning `CompileError::Tier2Required`
/// if any unsupported Tier-2 feature or syntax is encountered.
pub fn parse_msl(source: &str, defines: &[(String, String)]) -> Result<MslModule, CompileError> {
    detect_tier2_features(source)?;
    let preprocessed = preprocess_msl(source, defines);
    let tokens = tokenize(&preprocessed)?;
    let mut parser = Parser::new(tokens);
    parser.parse_module()
}
