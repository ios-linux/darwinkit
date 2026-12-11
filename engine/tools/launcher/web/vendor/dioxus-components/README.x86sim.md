# DioxusLabs components, vendored

`primitives/` (dioxus-primitives) and `dioxus-attributes/` from https://github.com/DioxusLabs/components at commit
2551f9c4b4dfc305a75e03ac59a647b087899397, MIT OR Apache-2.0 (LICENSE-MIT, LICENSE-APACHE). The crates aren't on
crates.io.

Changes for x86Sim:
- The workspace-inherited dependency versions (dioxus, dioxus-rsx, tracing) are written out.
- A `focus-trap` feature, off here, gates `FOCUS_TRAP_JS` and the components that load it (dialog, alert dialog,
  popover, and the date picker and calendar, which use the popover). Its `asset!()` bakes the absolute path of its source file into the WebAssembly, so the page's bytes would
  depend on where cargo keeps the sources, and CI's `build/web.sh --check` couldn't match the committed build. The
  hub uses native dialogs and popovers anyway: these components run `document::eval`, which the page's CSP refuses.
- `[lints.rust]` allows dead code and deprecations: with those components left out, some helpers go unused.
- `dioxus` without its default features, and `dioxus-sdk-time` optional behind a `time` feature (off here, with the
  context menu, select, combobox and toast that need it): otherwise they turn dioxus' defaults back on for the whole
  page (its logger, manganis, devtools), about 115 KB of WebAssembly the hub doesn't use.
