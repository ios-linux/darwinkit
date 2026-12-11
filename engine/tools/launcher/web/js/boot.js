// Starts the page's WebAssembly (wasm-bindgen's glue, hub.js) once the scripts it calls (engine.js, pairview.js) are in.
import init from "./hub.js";
init({ module_or_path: "hub_bg.wasm" });
