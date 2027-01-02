//! Swift 5.9–6.4 Compiler Plugin Message Protocol (`OpenAppleMacrosServer`) implementation.
//!
//! Framing (matching Apple's `SwiftCompilerPluginMessageHandling`):
//! - Little-endian `u64` byte length prefix (`8` bytes)
//! - UTF-8 JSON `HostToPluginMessage` / `PluginToHostMessage` payload
//!
//! Supports `getCapability` (respecting `hostCapability.hasExpandMacroResult` for Swift 5.9/5.10
//! vs Swift 6.x response envelope selection), `loadPluginLibrary`, `expandFreestandingMacro`, and
//! `expandAttachedMacro` for Apple SDK macros (`SwiftUIMacros`, `FoundationMacros`,
//! `SwiftDataMacros`, `ObservationMacros`, `PreviewsMacros`, `AppIntentsMacros`, `TipKitMacros`,
//! `TestingMacros`).

use crate::json::{obj, parse_json, JsonValue};
use std::collections::BTreeSet;
use std::io::{Read, Write};

pub const PROTOCOL_VERSION: u64 = 6;
pub const MAX_PLUGIN_FRAME_BYTES: usize = 32 * 1024 * 1024;

pub const BUILTIN_APPLE_MACRO_MODULES: &[&str] = &[
    "SwiftUIMacros",
    "FoundationMacros",
    "FoundationModelsMacros",
    "PreviewsMacros",
    "SwiftDataMacros",
    "AppIntentsMacros",
    "TipKitMacros",
    "ObservationMacros",
    "TestingMacros",
];

/// Stateful Swift compiler macro plugin server speaking Apple's framed `PluginMessage` protocol.
pub struct MacroPluginServer {
    loaded_modules: BTreeSet<String>,
    host_has_expand_macro_result: bool,
    preview_counter: u64,
}

impl Default for MacroPluginServer {
    fn default() -> Self {
        Self::new()
    }
}

impl MacroPluginServer {
    pub fn new() -> Self {
        let mut loaded_modules = BTreeSet::new();
        for &m in BUILTIN_APPLE_MACRO_MODULES {
            loaded_modules.insert(m.to_string());
        }
        Self {
            loaded_modules,
            host_has_expand_macro_result: true,
            preview_counter: 0,
        }
    }

    pub fn loaded_modules(&self) -> Vec<String> {
        self.loaded_modules.iter().cloned().collect()
    }

    /// Reads one length-prefixed JSON message from `reader`. Returns `Ok(None)` on clean EOF.
    pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<JsonValue>, String> {
        let mut len_buf = [0u8; 8];
        let mut off = 0usize;
        while off < 8 {
            match reader.read(&mut len_buf[off..]) {
                Ok(0) if off == 0 => return Ok(None),
                Ok(0) => return Err("truncated 8-byte plugin message header".to_string()),
                Ok(n) => off += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("read error: {e}")),
            }
        }
        let len = u64::from_le_bytes(len_buf) as usize;
        if len == 0 || len > MAX_PLUGIN_FRAME_BYTES {
            return Err(format!("invalid plugin frame length {len}"));
        }
        let mut payload = vec![0u8; len];
        reader
            .read_exact(&mut payload)
            .map_err(|e| format!("reading {len}-byte plugin payload: {e}"))?;
        let text = String::from_utf8(payload).map_err(|_| "plugin payload not UTF-8".to_string())?;
        parse_json(&text).map(Some)
    }

    /// Writes one length-prefixed JSON message to `writer`.
    pub fn write_frame<W: Write>(writer: &mut W, msg: &JsonValue) -> Result<(), String> {
        let json = msg.to_json_string();
        let bytes = json.as_bytes();
        let hdr = (bytes.len() as u64).to_le_bytes();
        writer
            .write_all(&hdr)
            .and_then(|_| writer.write_all(bytes))
            .and_then(|_| writer.flush())
            .map_err(|e| format!("writing plugin frame: {e}"))
    }

    /// Runs the blocking stdin/stdout plugin message loop until EOF.
    pub fn serve_stdio<R: Read, W: Write>(
        &mut self,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<(), String> {
        while let Some(req) = Self::read_frame(reader)? {
            let resp = self.handle_message(&req);
            Self::write_frame(writer, &resp)?;
        }
        Ok(())
    }

    fn wrap_expansion_result(
        &self,
        is_attached: bool,
        expanded: Option<String>,
        diagnostics: Vec<JsonValue>,
    ) -> JsonValue {
        if self.host_has_expand_macro_result {
            obj([(
                "expandMacroResult",
                obj([
                    (
                        "expandedSource",
                        expanded.map(JsonValue::String).unwrap_or(JsonValue::Null),
                    ),
                    ("diagnostics", JsonValue::Array(diagnostics)),
                ]),
            )])
        } else if is_attached {
            let sources = match expanded {
                Some(s) if !s.is_empty() => vec![JsonValue::String(s)],
                _ => Vec::new(),
            };
            obj([(
                "expandAttachedMacroResult",
                obj([
                    ("expandedSources", JsonValue::Array(sources)),
                    ("diagnostics", JsonValue::Array(diagnostics)),
                ]),
            )])
        } else {
            obj([(
                "expandFreestandingMacroResult",
                obj([
                    (
                        "expandedSource",
                        expanded.map(JsonValue::String).unwrap_or(JsonValue::Null),
                    ),
                    ("diagnostics", JsonValue::Array(diagnostics)),
                ]),
            )])
        }
    }

    /// Handles a single `HostToPluginMessage` JSON object and returns a `PluginToHostMessage`.
    pub fn handle_message(&mut self, msg: &JsonValue) -> JsonValue {
        if let Some(cap_req) = msg.get("getCapability") {
            if let Some(hc) = cap_req.get("capability") {
                if let Some(JsonValue::Bool(b)) = hc.get("hasExpandMacroResult") {
                    self.host_has_expand_macro_result = *b;
                } else if let Some(ver) = hc.get("protocolVersion").and_then(|v| v.as_u64()) {
                    self.host_has_expand_macro_result = ver >= 6;
                }
            }
            return obj([(
                "getCapabilityResult",
                obj([(
                    "capability",
                    obj([
                        ("protocolVersion", JsonValue::Number(PROTOCOL_VERSION as f64)),
                        ("features", JsonValue::Array(vec![JsonValue::String("load-plugin-library".into())])),
                    ]),
                )]),
            )]);
        }

        if let Some(load) = msg.get("loadPluginLibrary") {
            let module = load
                .get("moduleName")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let loaded = !module.is_empty();
            if loaded {
                self.loaded_modules.insert(module);
            }
            return obj([(
                "loadPluginLibraryResult",
                obj([
                    ("loaded", JsonValue::Bool(loaded)),
                    ("diagnostics", JsonValue::Array(Vec::new())),
                ]),
            )]);
        }

        if let Some(req) = msg.get("expandFreestandingMacro") {
            let macro_name = extract_macro_name(req);
            let source = extract_syntax_source(req, "syntax");
            let (expanded, diagnostics) = self.expand_freestanding(&macro_name, &source);
            return self.wrap_expansion_result(false, expanded, diagnostics);
        }

        if let Some(req) = msg.get("expandAttachedMacro") {
            let macro_name = extract_macro_name(req);
            let role = req
                .get("macroRole")
                .and_then(|v| v.as_str())
                .unwrap_or("member");
            let decl_src = extract_syntax_source(req, "declarationSyntax");
            let attr_src = extract_syntax_source(req, "attributeSyntax");
            let (expanded, diagnostics) = expand_attached(&macro_name, role, &attr_src, &decl_src);
            return self.wrap_expansion_result(true, expanded, diagnostics);
        }

        self.wrap_expansion_result(
            false,
            None,
            vec![diagnostic_error("unsupported plugin message request")],
        )
    }

    fn expand_freestanding(&mut self, macro_name: &str, src: &str) -> (Option<String>, Vec<JsonValue>) {
        match macro_name {
            "PreviewMacro" | "Preview" => {
                self.preview_counter += 1;
                let suffix = fnv1a_64_hex(src, self.preview_counter);
                let body = src
                    .find('{')
                    .and_then(|i| src.rfind('}').map(|j| &src[i..=j]))
                    .unwrap_or("{ EmptyView() }");
                let expanded = format!(
                    "enum _DarwinKitPreview_{suffix} {{\n    @MainActor @SwiftUI.ViewBuilder static func _make() -> some View {body}\n}}"
                );
                (Some(expanded), Vec::new())
            }
            "URLMacro" | "URL" => {
                if let Some(url) = extract_first_quoted_literal(src) {
                    if url.contains("://") {
                        let escaped = url.replace('\\', "\\\\").replace('"', "\\\"");
                        return (
                            Some(format!("Foundation.URL(string: \"{escaped}\")!")),
                            Vec::new(),
                        );
                    }
                    return (
                        None,
                        vec![diagnostic_error(&format!("invalid URL literal: {url:?}"))],
                    );
                }
                (
                    None,
                    vec![diagnostic_error("#URL requires a static string literal argument")],
                )
            }
            "PredicateMacro" | "Predicate" => {
                let body = src
                    .find('{')
                    .and_then(|i| src.rfind('}').map(|j| &src[i..=j]))
                    .unwrap_or("{ _ in true }");
                (Some(format!("Foundation.Predicate {body}")), Vec::new())
            }
            "StringifyMacro" | "stringify" => {
                let inner = src
                    .find('(')
                    .and_then(|i| src.rfind(')').map(|j| src[i + 1..j].trim()))
                    .unwrap_or("");
                let escaped = inner.replace('\\', "\\\\").replace('"', "\\\"");
                (Some(format!("({inner}, \"{escaped}\")")), Vec::new())
            }
            "ExpectMacro" | "expect" => {
                let inner = src
                    .find('(')
                    .and_then(|i| src.rfind(')').map(|j| src[i + 1..j].trim()))
                    .unwrap_or("true");
                (Some(format!("assert({inner})")), Vec::new())
            }
            "RequireMacro" | "require" => {
                let Some(inner) = src
                    .find('(')
                    .and_then(|i| src.rfind(')').map(|j| src[i + 1..j].trim()))
                    .filter(|s| !s.is_empty())
                else {
                    return (
                        None,
                        vec![diagnostic_error("#require expects a non-empty optional or boolean expression")],
                    );
                };
                let escaped = inner.replace('\\', "\\\\").replace('"', "\\\"");
                // Valid Swift 5.9–6.4 optional unwrap with zero Foundation dependency and no
                // invalid `-> _` closure placeholder: `??` infers the unwrapped type `T` from
                // the LHS `Optional<T>`, and the single-statement throwing closure invokes an
                // explicit `-> any Swift.Error` builder carrying the diagnostic message.
                let expanded = format!(
                    "try ({inner}) ?? {{ throw ({{ () -> any Swift.Error in struct _DKRequireError: Swift.Error, Swift.CustomStringConvertible {{ let description: Swift.String }}; return _DKRequireError(description: \"Expectation failed: {escaped}\") }})() }}()"
                );
                (Some(expanded), Vec::new())
            }
            _ => (
                None,
                vec![diagnostic_error(&format!(
                    "unsupported freestanding macro '{macro_name}' in Windows shim"
                ))],
            ),
        }
    }
}

fn fnv1a_64_hex(text: &str, salt: u64) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ salt;
    for &b in text.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn extract_macro_name(req: &JsonValue) -> String {
    if let Some(m) = req.get("macro") {
        if let Some(n) = m.get("typeName").and_then(|v| v.as_str()) {
            return n.to_string();
        }
        if let Some(n) = m.get("name").and_then(|v| v.as_str()) {
            return n.to_string();
        }
    }
    String::new()
}

fn extract_syntax_source(req: &JsonValue, field: &str) -> String {
    req.get(field)
        .and_then(|v| v.get("source"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn diagnostic_error(message: &str) -> JsonValue {
    obj([
        ("message", JsonValue::String(message.to_string())),
        ("severity", JsonValue::String("error".to_string())),
        (
            "position",
            obj([
                ("fileName", JsonValue::String(String::new())),
                ("offset", JsonValue::Number(0.0)),
            ]),
        ),
        ("highlights", JsonValue::Array(Vec::new())),
        ("notes", JsonValue::Array(Vec::new())),
        ("fixIts", JsonValue::Array(Vec::new())),
    ])
}

fn extract_first_quoted_literal(src: &str) -> Option<String> {
    let start = src.find('"')? + 1;
    let rest = &src[start..];
    let mut out = String::new();
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn extract_decl_ident(decl: &str) -> String {
    for kw in ["var ", "let ", "class ", "struct ", "actor ", "enum ", "func "] {
        if let Some(pos) = decl.find(kw) {
            let tail = decl[pos + kw.len()..].trim_start();
            let ident: String = tail
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() {
                return ident;
            }
        }
    }
    "value".to_string()
}

/// Parses `var <ident>: <Type> = <DefaultExpr>` from a Swift `@Entry` property declaration.
/// Returns `Ok((ident, type_name, default_expr))` or `Err(reason)` if either type or initializer is missing.
fn parse_entry_property(decl: &str) -> Result<(String, String, String), String> {
    let var_pos = decl
        .find("var ")
        .ok_or_else(|| "@Entry can only be applied to a 'var' property declaration".to_string())?;
    let after_var = decl[var_pos + 4..].trim();
    let ident: String = after_var
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if ident.is_empty() {
        return Err("@Entry property declaration is missing an identifier".to_string());
    }
    let rest = after_var[ident.len()..].trim_start();
    let after_colon = rest
        .strip_prefix(':')
        .ok_or_else(|| format!("@Entry property '{ident}' must declare an explicit Swift type annotation"))?
        .trim_start();
    let eq_pos = after_colon
        .find('=')
        .ok_or_else(|| format!("@Entry property '{ident}' must provide a default value initializer"))?;
    let ty = after_colon[..eq_pos].trim();
    let default_expr = after_colon[eq_pos + 1..].trim();
    if ty.is_empty() || default_expr.is_empty() {
        return Err(format!(
            "@Entry property '{ident}' has empty type or default value expression"
        ));
    }
    Ok((ident, ty.to_string(), default_expr.to_string()))
}

/// Strips leading Swift visibility/storage modifiers before `var <ident>` so the generated
/// `@ObservationIgnored private var _<ident>` storage peer is always valid Swift syntax.
fn strip_leading_var_modifiers(decl: &str) -> &str {
    if let Some(pos) = decl.find("var ") {
        &decl[pos..]
    } else {
        decl.trim_start()
    }
}

fn expand_attached(
    macro_name: &str,
    role: &str,
    _attr_src: &str,
    decl_src: &str,
) -> (Option<String>, Vec<JsonValue>) {
    let ident = extract_decl_ident(decl_src);
    match (macro_name, role) {
        ("ObservableMacro" | "Observable", "member") => (
            Some(
                "@ObservationIgnored private let _$observationRegistrar = Observation.ObservationRegistrar()\n\
                 internal nonisolated func access<Member>(keyPath: KeyPath<Self, Member>) {\n\
                     _$observationRegistrar.access(self, keyPath: keyPath)\n\
                 }\n\
                 internal nonisolated func withMutation<Member, MutationResult>(keyPath: KeyPath<Self, Member>, _ mutation: () throws -> MutationResult) rethrows -> MutationResult {\n\
                     try _$observationRegistrar.withMutation(of: self, keyPath: keyPath, mutation)\n\
                 }"
                    .to_string(),
            ),
            Vec::new(),
        ),
        ("ObservableMacro" | "Observable", "extension") => (
            Some(format!("extension {ident}: Observation.Observable {{}}")),
            Vec::new(),
        ),
        ("ObservableMacro" | "Observable", "memberAttribute") => {
            if decl_src.contains("var ") && !decl_src.contains("@ObservationIgnored") {
                (Some("@ObservationTracked".to_string()), Vec::new())
            } else {
                (Some(String::new()), Vec::new())
            }
        }
        ("ObservationTrackedMacro" | "ObservationTracked", "accessor") => (
            Some(format!(
                "{{\n    @storageRestrictions(initializes: _{ident})\n    init(initialValue) {{ _{ident} = initialValue }}\n    get {{ access(keyPath: \\.{ident}); return _{ident} }}\n    set {{ withMutation(keyPath: \\.{ident}) {{ _{ident} = newValue }} }}\n}}"
            )),
            Vec::new(),
        ),
        ("ObservationTrackedMacro" | "ObservationTracked", "peer") => {
            // Strip leading access/storage modifiers (e.g. `public`, `internal`, `weak`) so we
            // NEVER emit invalid Swift like `public @ObservationIgnored private var _x`.
            let var_tail = strip_leading_var_modifiers(decl_src);
            let backing = var_tail.replacen(
                &format!("var {ident}"),
                &format!("@ObservationIgnored private var _{ident}"),
                1,
            );
            (Some(backing), Vec::new())
        }
        ("EntryMacro" | "Entry", "accessor") => match parse_entry_property(decl_src) {
            Ok((name, _, _)) => (
                Some(format!(
                    "{{\n    get {{ self[__Key_{name}.self] }}\n    set {{ self[__Key_{name}.self] = newValue }}\n}}"
                )),
                Vec::new(),
            ),
            Err(reason) => (None, vec![diagnostic_error(&reason)]),
        },
        ("EntryMacro" | "Entry", "peer") => match parse_entry_property(decl_src) {
            Ok((name, ty, default_expr)) => (
                Some(format!(
                    "private struct __Key_{name}: SwiftUI.EnvironmentKey {{\n    static let defaultValue: {ty} = {default_expr}\n}}"
                )),
                Vec::new(),
            ),
            Err(reason) => (None, vec![diagnostic_error(&reason)]),
        },
        ("ModelMacro" | "Model", "extension") => (
            Some(format!("extension {ident}: SwiftData.PersistentModel {{}}")),
            Vec::new(),
        ),
        (
            "ObservationIgnoredMacro"
            | "ObservationIgnored"
            | "TransientMacro"
            | "AttributeMacro"
            | "RelationshipMacro",
            _,
        ) => (Some(String::new()), Vec::new()),
        _ => (
            None,
            vec![diagnostic_error(&format!(
                "unsupported attached macro '{macro_name}' (role='{role}') in Windows shim"
            ))],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn framed_plugin_protocol_handles_capability_load_and_macro_expansions() {
        let mut server = MacroPluginServer::new();
        let requests = [
            r#"{"getCapability":{"capability":{"protocolVersion":6,"hasExpandMacroResult":true}}}"#,
            r#"{"loadPluginLibrary":{"libraryPath":"C:\\dk\\SwiftUIMacros.dll","moduleName":"SwiftUIMacros"}}"#,
            r##"{"expandFreestandingMacro":{"macro":{"moduleName":"FoundationMacros","typeName":"URLMacro"},"syntax":{"kind":"expression","source":"#URL(\"https://ios-linux.org/darwinkit\")"}}}"##,
            r#"{"expandAttachedMacro":{"macro":{"moduleName":"ObservationMacros","typeName":"ObservableMacro"},"macroRole":"extension","attributeSyntax":{"kind":"attribute","source":"@Observable"},"declarationSyntax":{"kind":"declaration","source":"final class CounterModel { var count = 0 }"}}}"#,
            r#"{"expandAttachedMacro":{"macro":{"moduleName":"SwiftUIMacros","typeName":"EntryMacro"},"macroRole":"peer","attributeSyntax":{"kind":"attribute","source":"@Entry"},"declarationSyntax":{"kind":"declaration","source":"var accentTheme: String = \"dark\""}}}"#,
            r#"{"expandAttachedMacro":{"macro":{"moduleName":"ObservationMacros","typeName":"ObservationTrackedMacro"},"macroRole":"peer","attributeSyntax":{"kind":"attribute","source":"@ObservationTracked"},"declarationSyntax":{"kind":"declaration","source":"public var count: Int = 0"}}}"#,
        ];

        let mut input = Vec::new();
        for req in requests {
            let v = parse_json(req).unwrap();
            MacroPluginServer::write_frame(&mut input, &v).unwrap();
        }

        let mut reader = Cursor::new(input);
        let mut output = Vec::new();
        server.serve_stdio(&mut reader, &mut output).unwrap();

        let mut resp_cursor = Cursor::new(output);
        let r0 = MacroPluginServer::read_frame(&mut resp_cursor).unwrap().unwrap();
        assert_eq!(
            r0.get("getCapabilityResult")
                .and_then(|v| v.get("capability"))
                .and_then(|v| v.get("protocolVersion"))
                .and_then(|v| v.as_u64()),
            Some(PROTOCOL_VERSION)
        );

        let r1 = MacroPluginServer::read_frame(&mut resp_cursor).unwrap().unwrap();
        assert_eq!(
            r1.get("loadPluginLibraryResult").and_then(|v| v.get("loaded")),
            Some(&JsonValue::Bool(true))
        );

        let r2 = MacroPluginServer::read_frame(&mut resp_cursor).unwrap().unwrap();
        assert_eq!(
            r2.get("expandMacroResult")
                .and_then(|v| v.get("expandedSource"))
                .and_then(|v| v.as_str()),
            Some("Foundation.URL(string: \"https://ios-linux.org/darwinkit\")!")
        );

        let r3 = MacroPluginServer::read_frame(&mut resp_cursor).unwrap().unwrap();
        assert_eq!(
            r3.get("expandMacroResult")
                .and_then(|v| v.get("expandedSource"))
                .and_then(|v| v.as_str()),
            Some("extension CounterModel: Observation.Observable {}")
        );

        // EntryMacro peer must emit concrete Swift type & default value (never Any / fatalError).
        let r4 = MacroPluginServer::read_frame(&mut resp_cursor).unwrap().unwrap();
        let entry_peer = r4
            .get("expandMacroResult")
            .and_then(|v| v.get("expandedSource"))
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(entry_peer.contains("static let defaultValue: String = \"dark\""));
        assert!(!entry_peer.contains("fatalError"));

        // ObservationTracked peer must strip leading `public` modifier cleanly.
        let r5 = MacroPluginServer::read_frame(&mut resp_cursor).unwrap().unwrap();
        let obs_peer = r5
            .get("expandMacroResult")
            .and_then(|v| v.get("expandedSource"))
            .and_then(|v| v.as_str())
            .unwrap();
        assert_eq!(obs_peer, "@ObservationIgnored private var _count: Int = 0");

        assert!(MacroPluginServer::read_frame(&mut resp_cursor).unwrap().is_none());
    }

    #[test]
    fn handles_unique_previews_require_unwrap_entry_errors_and_swift510_compat() {
        let mut server = MacroPluginServer::new();

        // Two #Preview blocks must generate distinct non-colliding enum names.
        let p_req = parse_json(
            r##"{"expandFreestandingMacro":{"macro":{"typeName":"PreviewMacro"},"syntax":{"source":"#Preview { Text(\"A\") }"}}}"##,
        )
        .unwrap();
        let p1 = server.handle_message(&p_req);
        let p2 = server.handle_message(&p_req);
        let s1 = p1.get("expandMacroResult").unwrap().get("expandedSource").unwrap().as_str().unwrap();
        let s2 = p2.get("expandMacroResult").unwrap().get("expandedSource").unwrap().as_str().unwrap();
        assert_ne!(s1, s2, "consecutive #Preview blocks must never collide");
        assert!(s1.contains("@MainActor @SwiftUI.ViewBuilder static func _make() -> some View"));

        // #require(opt) must expand to valid Swift 5.9/6.x optional unwrap (no `-> _`, no NSError, no assert).
        let req_req = parse_json(
            r##"{"expandFreestandingMacro":{"macro":{"typeName":"RequireMacro"},"syntax":{"source":"#require(user.name)"}}}"##,
        )
        .unwrap();
        let req_resp = server.handle_message(&req_req);
        let req_src = req_resp
            .get("expandMacroResult")
            .unwrap()
            .get("expandedSource")
            .unwrap()
            .as_str()
            .unwrap();
        assert!(req_src.starts_with("try (user.name) ?? { throw ("));
        assert!(req_src.contains("-> any Swift.Error in"));
        assert!(req_src.contains("_DKRequireError: Swift.Error, Swift.CustomStringConvertible"));
        assert!(!req_src.contains("-> _"));
        assert!(!req_src.contains("NSError"));
        assert!(!req_src.contains("NSLocalizedDescriptionKey"));
        assert!(!req_src.contains("assert("));

        // @Entry missing explicit type annotation must fail honestly with a diagnostic.
        let bad_entry = parse_json(
            r#"{"expandAttachedMacro":{"macro":{"typeName":"EntryMacro"},"macroRole":"peer","declarationSyntax":{"source":"var theme = \"dark\""}}}"#,
        )
        .unwrap();
        let bad_entry_resp = server.handle_message(&bad_entry);
        assert_eq!(
            bad_entry_resp.get("expandMacroResult").unwrap().get("expandedSource"),
            Some(&JsonValue::Null)
        );
        assert_eq!(
            bad_entry_resp
                .get("expandMacroResult")
                .unwrap()
                .get("diagnostics")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Swift 5.9/5.10 host capability (`hasExpandMacroResult: false`) selects legacy response keys.
        let legacy_cap = parse_json(
            r#"{"getCapability":{"capability":{"protocolVersion":5,"hasExpandMacroResult":false}}}"#,
        )
        .unwrap();
        let _ = server.handle_message(&legacy_cap);
        let legacy_free = server.handle_message(&req_req);
        assert!(legacy_free.get("expandFreestandingMacroResult").is_some());
        let attached_req = parse_json(
            r#"{"expandAttachedMacro":{"macro":{"typeName":"ModelMacro"},"macroRole":"extension","declarationSyntax":{"source":"class Item {}"}}}"#,
        )
        .unwrap();
        let legacy_att = server.handle_message(&attached_req);
        assert!(legacy_att.get("expandAttachedMacroResult").is_some());

        // Oversized frame rejection.
        let mut huge = Cursor::new((u64::MAX).to_le_bytes().to_vec());
        assert!(MacroPluginServer::read_frame(&mut huge).is_err());
    }
}
