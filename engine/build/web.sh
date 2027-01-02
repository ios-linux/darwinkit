#!/bin/sh
# The hub's page (tools/launcher/web: Rust, Dioxus, compiled to WebAssembly) built into tools/launcher/core/src/share/dist,
# which x86sim serve embeds. No Node: cargo builds the WebAssembly (the toolchain in web/rust-toolchain.toml),
# wasm-bindgen-cli (cargo-installed, the version the page's Cargo.lock pins) makes its JS glue, Binaryen's wasm-opt -Oz
# (pinned version and checksum) shrinks the WASM bundle deterministically, and Tailwind's standalone binary (pinned
# version and checksum) builds the CSS. dist is committed, so building the Rust side needs none of this.
#   build/web.sh           build into dist
#   build/web.sh --check   build into a scratch dir and fail when it differs from the committed dist (CI)
# Tools are kept in $X86SIM_WEB_TOOLS (default ~/.cache/x86sim/web-tools); the build in $CARGO_TARGET_DIR (default
# tools/launcher/web/target). Set X86SIM_WASM_OPT=0 to skip wasm-opt during fast local iteration.
set -eu
X=$(cd "$(dirname "$0")/.." && pwd)
W=$X/tools/launcher/web
T=${X86SIM_WEB_TOOLS:-$HOME/.cache/x86sim/web-tools}
TW_VERSION=4.3.5
TW_SHA256=e47695cee3f0d90623a91f3939b08bdee610eb5ad99340adff9d4145b284d6cc
BINARYEN_VERSION=123
BINARYEN_SHA256_X86_64=e959f2170af4c20c552e9de3a0253704d6a9d2766e8fdb88e4d6ac4bae9388fe
BINARYEN_SHA256_AARCH64=4b6bd61ba6cd3b18c993b4657d93426c782f9b91b74be0d38018cd8be1319376
mkdir -p "$T/bin"
# Tailwind's standalone CLI (no Node), checked against its release checksum
tw=$T/bin/tailwindcss-$TW_VERSION
if [ ! -x "$tw" ]; then
	curl -fsSL -o "$tw.part" "https://github.com/tailwindlabs/tailwindcss/releases/download/v$TW_VERSION/tailwindcss-linux-x64"
	echo "$TW_SHA256  $tw.part" | sha256sum -c --quiet
	chmod +x "$tw.part"
	mv "$tw.part" "$tw"
fi
# Binaryen wasm-opt (pinned release + SHA-256 on x86_64 & aarch64 Linux for byte-reproducible -Oz output)
wasm_opt=""
if [ "${X86SIM_WASM_OPT:-1}" != "0" ]; then
	barch=""
	bsha=""
	if [ "$(uname -s)" = "Linux" ]; then
		case "$(uname -m)" in
			x86_64)        barch=x86_64;  bsha=$BINARYEN_SHA256_X86_64 ;;
			aarch64|arm64) barch=aarch64; bsha=$BINARYEN_SHA256_AARCH64 ;;
		esac
	fi
	if [ -n "$barch" ]; then
		bdir=$T/binaryen-$BINARYEN_VERSION-$barch
		if [ ! -x "$bdir/bin/wasm-opt" ]; then
			btar=$T/binaryen-version_${BINARYEN_VERSION}-${barch}-linux.tar.gz.part
			btmp=$T/binaryen-extract.$$
			rm -rf "$btar" "$btmp"
			curl -fsSL -o "$btar" "https://github.com/WebAssembly/binaryen/releases/download/version_${BINARYEN_VERSION}/binaryen-version_${BINARYEN_VERSION}-${barch}-linux.tar.gz"
			echo "$bsha  $btar" | sha256sum -c --quiet
			mkdir -p "$btmp"
			tar -xzf "$btar" -C "$btmp"
			rm -f "$btar"
			rm -rf "$bdir"
			mv "$btmp/binaryen-version_${BINARYEN_VERSION}" "$bdir"
			rm -rf "$btmp"
		fi
		wasm_opt=$bdir/bin/wasm-opt
	elif command -v wasm-opt >/dev/null 2>&1; then
		wasm_opt=$(command -v wasm-opt)
	else
		echo "web.sh: warning: wasm-opt not found for $(uname -s)/$(uname -m); skipping -Oz optimization" >&2
	fi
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
# web/rust-toolchain.toml's (version and wasm32 target pinned), wasm-bindgen-cli the lockfile's, and Binaryen wasm-opt
# pinned by version and SHA-256. No path of this machine goes into the WebAssembly: each source root is mapped to a
# fixed name (rustc takes the last mapping that matches, so the general ones come first). Nothing stamps the time;
# SOURCE_DATE_EPOCH for any build script that would. No compiler wrapper (sccache) between cargo and rustc. Proc macros
# that bake an absolute path into the binary (manganis asset!()) are kept out: see
# web/vendor/dioxus-components/README.x86sim.md.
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
if [ -n "$wasm_opt" ]; then
	raw_kb=$(du -k "$OUT.new/hub_bg.wasm" | cut -f1)
	"$wasm_opt" -Oz \
		--enable-bulk-memory \
		--enable-nontrapping-float-to-int \
		--enable-sign-ext \
		--enable-mutable-globals \
		--enable-reference-types \
		--enable-multivalue \
		--enable-simd \
		--strip-debug \
		--strip-producers \
		"$OUT.new/hub_bg.wasm" -o "$OUT.new/hub_bg.wasm.opt"
	mv "$OUT.new/hub_bg.wasm.opt" "$OUT.new/hub_bg.wasm"
	opt_kb=$(du -k "$OUT.new/hub_bg.wasm" | cut -f1)
	echo "web.sh: wasm-opt -Oz: ${raw_kb} KB -> ${opt_kb} KB"
fi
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
