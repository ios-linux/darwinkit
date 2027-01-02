//! Structured, zero-overhead-when-off diagnostic mode for `mtlvk` (`BUG-CI-1`, `#127`).
//!
//! Replaces the legacy disconnected `surface-diag` Cargo feature and unread `MTLVK_DIAG` /
//! `MTLVK_DIAGNOSTICS` environment variables with a single canonical `MtlvkDiagMode`:
//! - `MTLVK_DIAG=none` (default): strictly zero runtime overhead (no `SurfaceDiag` allocation,
//!   no counter updates, no stderr emission).
//! - `MTLVK_DIAG=summary`: enables per-connection `SurfaceDiag` counters and structured JSON
//!   summary emission on `SIGUSR1`, connection close, and `idle-exit`.
//! - `MTLVK_DIAG=verbose`: enables `Summary` plus structured per-event JSON diagnostics for
//!   cache hits/misses, `DKSV` direct SPIR-V loads, DMA-BUF exports, and Vulkan Video probes.
//!
//! Legacy `MTLVK_SURFACE_DIAG=1` and `MTLVK_DIAGNOSTICS=1` are accepted as fallbacks when
//! `MTLVK_DIAG` is unset; setting `MTLVK_DIAG=none` explicitly overrides them.

use std::sync::OnceLock;

/// Structured runtime diagnostic verbosity for `mtlvk`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MtlvkDiagMode {
    /// Strictly zero overhead: no diagnostic allocations, counter mutations, or stderr logs.
    None,
    /// Low-overhead summary counters emitted on `SIGUSR1`, connection teardown, and idle exit.
    Summary,
    /// Summary counters plus per-event structured JSON diagnostics on stderr.
    Verbose,
}

impl MtlvkDiagMode {
    /// Parses a single `MTLVK_DIAG` value string (case-insensitive, trimmed).
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "none" | "0" | "off" | "false" => Some(Self::None),
            "summary" | "1" | "on" | "true" | "basic" => Some(Self::Summary),
            "verbose" | "2" | "full" | "debug" | "all" => Some(Self::Verbose),
            _ => None,
        }
    }

    /// Resolves `MtlvkDiagMode` from explicit env inputs:
    /// 1. `MTLVK_DIAG` takes strict precedence when set and non-empty.
    /// 2. Otherwise legacy `MTLVK_SURFACE_DIAG` or `MTLVK_DIAGNOSTICS` (`1`/`true`/`summary`/`verbose`).
    /// 3. Defaults to `MtlvkDiagMode::None` (zero overhead).
    pub fn resolve(
        mtlvk_diag: Option<&str>,
        legacy_surface_diag: Option<&str>,
        legacy_diagnostics: Option<&str>,
    ) -> Self {
        if let Some(raw) = mtlvk_diag.map(str::trim).filter(|s| !s.is_empty()) {
            return Self::parse_str(raw).unwrap_or(Self::None);
        }
        for legacy in [legacy_surface_diag, legacy_diagnostics].into_iter().flatten() {
            if let Some(mode) = Self::parse_str(legacy) {
                if mode != Self::None {
                    return mode;
                }
            }
        }
        Self::None
    }

    /// Cached process-wide `MtlvkDiagMode` read once from the environment.
    pub fn current() -> Self {
        static MODE: OnceLock<MtlvkDiagMode> = OnceLock::new();
        *MODE.get_or_init(|| {
            Self::resolve(
                std::env::var("MTLVK_DIAG").ok().as_deref(),
                std::env::var("MTLVK_SURFACE_DIAG").ok().as_deref(),
                std::env::var("MTLVK_DIAGNOSTICS").ok().as_deref(),
            )
        })
    }

    /// Returns `true` when any diagnostic mode (`Summary` or `Verbose`) is active.
    #[inline]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Returns `true` only when `Verbose` per-event diagnostics are active.
    #[inline]
    pub const fn is_verbose(self) -> bool {
        matches!(self, Self::Verbose)
    }

    /// Canonical lowercase label matching `MTLVK_DIAG` values.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Summary => "summary",
            Self::Verbose => "verbose",
        }
    }

    /// Emits a structured JSON diagnostic event on stderr ONLY when `self == Verbose`.
    /// When `self != Verbose`, `build_fields` is never invoked (strictly zero allocation/cost).
    #[inline]
    pub fn emit_verbose(self, event: &str, build_fields: impl FnOnce() -> String) {
        if self.is_verbose() {
            let fields = build_fields();
            if fields.is_empty() {
                eprintln!(
                    "{{\"event\":{},\"pid\":{},\"diag\":\"verbose\"}}",
                    crate::gpus::json_str(event),
                    std::process::id(),
                );
            } else {
                eprintln!(
                    "{{\"event\":{},\"pid\":{},\"diag\":\"verbose\",{}}}",
                    crate::gpus::json_str(event),
                    std::process::id(),
                    fields,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diag_mode_parsing_and_precedence() {
        // Default unset -> None (zero overhead).
        assert_eq!(MtlvkDiagMode::resolve(None, None, None), MtlvkDiagMode::None);
        assert!(!MtlvkDiagMode::None.is_enabled());
        assert!(!MtlvkDiagMode::None.is_verbose());
        assert_eq!(MtlvkDiagMode::None.as_str(), "none");

        // Canonical MTLVK_DIAG values.
        assert_eq!(MtlvkDiagMode::resolve(Some("none"), None, None), MtlvkDiagMode::None);
        assert_eq!(MtlvkDiagMode::resolve(Some("summary"), None, None), MtlvkDiagMode::Summary);
        assert_eq!(MtlvkDiagMode::resolve(Some("SUMMARY"), None, None), MtlvkDiagMode::Summary);
        assert_eq!(MtlvkDiagMode::resolve(Some("verbose"), None, None), MtlvkDiagMode::Verbose);
        assert_eq!(MtlvkDiagMode::resolve(Some("2"), None, None), MtlvkDiagMode::Verbose);
        assert!(MtlvkDiagMode::Summary.is_enabled());
        assert!(!MtlvkDiagMode::Summary.is_verbose());
        assert!(MtlvkDiagMode::Verbose.is_enabled());
        assert!(MtlvkDiagMode::Verbose.is_verbose());

        // Legacy MTLVK_SURFACE_DIAG / MTLVK_DIAGNOSTICS map cleanly when MTLVK_DIAG is unset.
        assert_eq!(MtlvkDiagMode::resolve(None, Some("1"), None), MtlvkDiagMode::Summary);
        assert_eq!(MtlvkDiagMode::resolve(None, None, Some("1")), MtlvkDiagMode::Summary);
        assert_eq!(MtlvkDiagMode::resolve(None, None, Some("verbose")), MtlvkDiagMode::Verbose);

        // Explicit MTLVK_DIAG=none strictly overrides legacy env vars (benchmark discipline).
        assert_eq!(
            MtlvkDiagMode::resolve(Some("none"), Some("1"), Some("1")),
            MtlvkDiagMode::None
        );

        // Unknown values fail closed to None.
        assert_eq!(
            MtlvkDiagMode::resolve(Some("invalid_mode"), Some("1"), None),
            MtlvkDiagMode::None
        );
    }

    #[test]
    fn emit_verbose_does_not_evaluate_closure_when_none_or_summary() {
        let mut called = false;
        MtlvkDiagMode::None.emit_verbose("test", || {
            called = true;
            "\"k\":1".to_string()
        });
        assert!(!called, "None mode must never invoke diagnostic formatter");

        MtlvkDiagMode::Summary.emit_verbose("test", || {
            called = true;
            "\"k\":1".to_string()
        });
        assert!(!called, "Summary mode must not invoke verbose formatter");

        MtlvkDiagMode::Verbose.emit_verbose("test", || {
            called = true;
            "\"k\":1".to_string()
        });
        assert!(called, "Verbose mode must invoke verbose formatter");
    }
}
