#!/bin/sh
# The hub's page (tools/launcher/web: Rust, Dioxus, compiled to WebAssembly) built into tools/launcher/core/src/share/dist,
# which x86sim serve embeds. No Node: cargo builds the WebAssembly (the toolchain in web/rust-toolchain.toml),
# wasm-bindgen-cli (cargo-installed, the version the page's Cargo.lock pins) makes its JS glue, and Tailwind's standalone
# binary (pinned version and checksum) the CSS. dist is committed, so building the Rust side needs none of this.
#   build/web.sh           build into dist
#   build/web.sh --check   build into a scratch dir and fail when it differs from the committed dist (CI)
# Tools are kept in $X86SIM_WEB_TOOLS (default ~/.cache/x86sim/web-tools); the build in $CARGO_TARGET_DIR (default
# tools/launcher/web/target).
set -eu
X=$(cd "$(dirname "$0")/.." && pwd)
W=$X/tools/launcher/web
T=${X86SIM_WEB_TOOLS:-$HOME/.cache/x86sim/web-tools}
TW_VERSION=4.3.5
TW_SHA256=e47695cee3f0d90623a91f3939b08bdee610eb5ad99340adff9d4145b284d6cc
mkdir -p "$T/bin"
# Tailwind's standalone CLI (no Node), checked against its release checksum
tw=$T/bin/tailwindcss-$TW_VERSION
if [ ! -x "$tw" ]; then
	curl -fsSL -o "$tw.part" "https://github.com/tailwindlabs/tailwindcss/releases/download/v$TW_VERSION/tailwindcss-linux-x64"
	echo "$TW_SHA256  $tw.part" | sha256sum -c --quiet
	chmod +x "$tw.part"
	mv "$tw.part" "$tw"
fi
# wasm-bindgen-cli: the version the page's lockfile has
WB=$(awk '/^name = "wasm-bindgen"$/{getline; gsub(/version = |"/, ""); print; exit}' "$W/Cargo.lock")
if ! "$T/bin/wasm-bindgen" --version 2>/dev/null | grep -qx "wasm-bindgen $WB"; then
	cargo install --locked --quiet wasm-bindgen-cli --version "$WB" --root "$T"
fi
OUT=$X/tools/launcher/core/src/share/dist
[ "${1:-}" = --check ] && OUT=$(mktemp -d "${X86SIM_SCRATCH:-$HOME/.cache}/x86sim-web.XXXXXX") && trap 'rm -rf "$OUT"' EXIT
cd "$W"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$W/target}
# The same bytes on every machine (CI's --check compares them with the committed dist). The toolchain is
# web/rust-toolchain.toml's (version and wasm32 target pinned), wasm-bindgen-cli the lockfile's, no wasm-opt. No path
# of this machine goes into the WebAssembly: each source root is mapped to a fixed name (rustc takes the last mapping
# that matches, so the general ones come first). Nothing stamps the time; SOURCE_DATE_EPOCH for any build script that
# would. No compiler wrapper (sccache) between cargo and rustc. Proc macros that bake an absolute path into the binary
# (manganis asset!()) are kept out: see web/vendor/dioxus-components/README.x86sim.md.
TC=$(rustup show active-toolchain | cut -d' ' -f1)
rustup target list --installed --toolchain "$TC" | grep -qx wasm32-unknown-unknown || rustup target add --toolchain "$TC" wasm32-unknown-unknown
RUSTUP_TC=$(rustc --print sysroot)
export RUSTFLAGS="--remap-path-prefix=$HOME=/home --remap-path-prefix=$X=/x86sim --remap-path-prefix=$W=/web --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$RUSTUP_TC=/toolchain"
export SOURCE_DATE_EPOCH=0
export RUSTC_WRAPPER=
cargo build --locked --release --target wasm32-unknown-unknown --quiet
rm -rf "$OUT.new"
mkdir -p "$OUT.new"
"$T/bin/wasm-bindgen" --target web --no-typescript --out-dir "$OUT.new" --out-name hub "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/x86sim-hub-web.wasm"
"$tw" --input style.css --output "$OUT.new/app.css" --minify 2>/dev/null
cp index.html js/engine.js js/pairview.js js/duo3d.js js/mic.js js/boot.js assets/icon.png "$OUT.new/"
if [ "${1:-}" = --check ]; then
	if ! diff -r "$OUT.new" "$X/tools/launcher/core/src/share/dist" >/dev/null; then
		diff -rq "$OUT.new" "$X/tools/launcher/core/src/share/dist" || true
		echo "web.sh: core/src/share/dist is not what tools/launcher/web builds: run build/web.sh and commit dist" >&2
		rm -rf "$OUT.new"
		exit 1
	fi
	rm -rf "$OUT.new"
	echo "web.sh: dist matches its source"
else
	rm -rf "$OUT"
	mv "$OUT.new" "$OUT"
	echo "web.sh: built $OUT ($(du -k "$OUT/hub_bg.wasm" | cut -f1) KB wasm)"
fi
