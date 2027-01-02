//! Native Windows-compatible protocol shims for Apple's Swift macro plugin server
//! (`OpenAppleMacrosServer`) and Swift Build service (`SWBBuildService`).
//!
//! Zero external crate dependencies so `cargo build --release --locked` and `cargo test` work
//! identically across Linux, Windows x86_64 (`windows-2025`), and Windows ARM64 (`aarch64-pc-windows-msvc`).

pub mod json;
pub mod macros_protocol;
pub mod msgpack;
pub mod swb_protocol;
