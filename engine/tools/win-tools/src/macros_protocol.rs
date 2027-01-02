//! Swift 5.9–6.4 Compiler Plugin Message Protocol (`OpenAppleMacrosServer`) implementation.
//!
//! Framing (matching Apple's `SwiftCompilerPluginMessageHandling`):
//! - Little-endian `u64` byte length prefix (`8` bytes)
//! - UTF-8 JSON `HostToPluginMessage` / `PluginToHostMessage` payload
//!
//! Supports `getCapability`, `loadPluginLibrary`, `expandFreestandingMacro`, and
//! `expandAttachedMacro` for Apple SDK macros (`SwiftUIMacros`, `FoundationMacros`,
//! `SwiftDataMacros`, `ObservationMacros`, `PreviewsMacros`, `AppIntentsMacros`, `TipKitMacros`).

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
#[derive(Default)]
pub struct MacroPluginServer {
    loaded_modules: BTreeSet<String>,
}

impl MacroPluginServer {
    pub fn new() -> Self {
        let mut loaded_modules = BTreeSet::new();
        for &m in BUILTIN_APPLE_MACRO_MODULES {
            loaded_modules.insert(m.to_string());
        }
        Self { loaded_modules }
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
    pub fn serve_stdio<R: Read, W: Write>(&mut self, reader: &mut R, writer: &mut W) -> Result<(), String> {
        while let Some(req) = Self::read_frame(reader)? {
            let resp = self.handle_message(&req);
            Self::write_frame(writer, &resp)?;
        }
        Ok(())
    }

    /// Handles a single `HostToPluginMessage` JSON object and returns a `PluginToHostMessage`.
    pub fn handle_message(&mut self, msg: &JsonValue) -> JsonValue {
        if msg.get("getCapability").is_some() {
            return obj([(
                "getCapabilityResult",
                obj([(
                    "capability",
                    obj([("protocolVersion", JsonValue::Number(PROTOCOL_VERSION as f64))]),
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
            let (expanded, diagnostics) = expand_freestanding(&macro_name, &source);
            return obj([(
                "expandMacroResult",
                obj([
                    (
                        "expandedSource",
                        expanded.map(JsonValue::String).unwrap_or(JsonValue::Null),
                    ),
                    ("diagnostics", JsonValue::Array(diagnostics)),
                ]),
            )]);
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
            return obj([(
                "expandMacroResult",
                obj([
                    (
                        "expandedSource",
                        expanded.map(JsonValue::String).unwrap_or(JsonValue::Null),
                    ),
                    ("diagnostics", JsonValue::Array(diagnostics)),
                ]),
            )]);
        }

        obj([(
            "expandMacroResult",
            obj([
                ("expandedSource", JsonValue::Null),
                (
                    "diagnostics",
                    JsonValue::Array(vec![diagnostic_error("unsupported plugin message request")]),
                ),
            ]),
        )])
    }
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

fn expand_freestanding(macro_name: &str, src: &str) -> (Option<String>, Vec<JsonValue>) {
    match macro_name {
        "PreviewMacro" | "Preview" => {
            // Strip #Preview(...) into an inert registry helper compatible with non-Xcode builds.
            let body = src
                .find('{')
                .and_then(|i| src.rfind('}').map(|j| &src[i..=j]))
                .unwrap_or("{ EmptyView() }");
            let expanded = format!(
                "enum _DarwinKitPreviewPlaceholder {{\n    @MainActor static func _make() -> some View {body}\n}}"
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
        "ExpectMacro" | "expect" | "RequireMacro" | "require" => {
            let inner = src
                .find('(')
                .and_then(|i| src.rfind(')').map(|j| src[i + 1..j].trim()))
                .unwrap_or("true");
            (Some(format!("assert({inner})")), Vec::new())
        }
        _ => (
            None,
            vec![diagnostic_error(&format!(
                "unsupported freestanding macro '{macro_name}' in Windows shim"
            ))],
        ),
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
            let backing = decl_src.replacen(&format!("var {ident}"), &format!("@ObservationIgnored private var _{ident}"), 1);
            (Some(backing), Vec::new())
        }
        ("EntryMacro" | "Entry", "accessor") => (
            Some(format!(
                "{{\n    get {{ self[__Key_{ident}.self] }}\n    set {{ self[__Key_{ident}.self] = newValue }}\n}}"
            )),
            Vec::new(),
        ),
        ("EntryMacro" | "Entry", "peer") => (
            Some(format!(
                "private struct __Key_{ident}: SwiftUI.EnvironmentKey {{\n    static var defaultValue: Any {{ fatalError(\"default value for {ident}\") }}\n}}"
            )),
            Vec::new(),
        ),
        ("ModelMacro" | "Model", "extension") => (
            Some(format!("extension {ident}: SwiftData.PersistentModel {{}}")),
            Vec::new(),
        ),
        ("ObservationIgnoredMacro" | "ObservationIgnored" | "TransientMacro" | "AttributeMacro" | "RelationshipMacro", _) => {
            (Some(String::new()), Vec::new())
        }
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
            r#"{"getCapability":{}}"#,
            r#"{"loadPluginLibrary":{"libraryPath":"C:\\dk\\SwiftUIMacros.dll","moduleName":"SwiftUIMacros"}}"#,
            r##"{"expandFreestandingMacro":{"macro":{"moduleName":"FoundationMacros","typeName":"URLMacro"},"syntax":{"kind":"expression","source":"#URL(\"https://ios-linux.org/darwinkit\")"}}}"##,
            r#"{"expandAttachedMacro":{"macro":{"moduleName":"ObservationMacros","typeName":"ObservableMacro"},"macroRole":"extension","attributeSyntax":{"kind":"attribute","source":"@Observable"},"declarationSyntax":{"kind":"declaration","source":"final class CounterModel { var count = 0 }"}}}"#,
            r#"{"expandAttachedMacro":{"macro":{"moduleName":"SwiftUIMacros","typeName":"EntryMacro"},"macroRole":"accessor","attributeSyntax":{"kind":"attribute","source":"@Entry"},"declarationSyntax":{"kind":"declaration","source":"var accentTheme: String = \"dark\""}}}"#,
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

        let r4 = MacroPluginServer::read_frame(&mut resp_cursor).unwrap().unwrap();
        let entry_src = r4
            .get("expandMacroResult")
            .and_then(|v| v.get("expandedSource"))
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(entry_src.contains("__Key_accentTheme.self"));

        assert!(MacroPluginServer::read_frame(&mut resp_cursor).unwrap().is_none());
    }

    #[test]
    fn rejects_invalid_url_macro_and_oversized_frames() {
        let mut server = MacroPluginServer::new();
        let bad = parse_json(
            r##"{"expandFreestandingMacro":{"macro":{"typeName":"URLMacro"},"syntax":{"source":"#URL(\"not a url\")"}}}"##,
        )
        .unwrap();
        let resp = server.handle_message(&bad);
        let diags = resp
            .get("expandMacroResult")
            .and_then(|v| v.get("diagnostics"))
            .and_then(|v| v.as_array())
            .unwrap();
        assert_eq!(diags.len(), 1);

        let mut huge = Cursor::new((u64::MAX).to_le_bytes().to_vec());
        assert!(MacroPluginServer::read_frame(&mut huge).is_err());
    }
}
