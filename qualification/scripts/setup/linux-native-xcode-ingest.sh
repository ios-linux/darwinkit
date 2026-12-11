#!/usr/bin/env bash
set -euo pipefail
umask 077
ulimit -c 0

die() { printf '::error::%s\n' "$*" >&2; exit 1; }
hash() { sha256sum < "$1" | cut -d ' ' -f 1; }

free_bytes() { df -PB1 "$1" | awk 'NR == 2 {print $4}'; }

# XIP Content is a sequence of PBZX XZ/raw chunks containing Apple odc CPIO.
# Index once to budget the selected data and preserve Apple's first-member
# hardlinks even when their data member is outside the extraction allowlist.
pbzx() {
  python3 - "$@" <<'PY'
from fnmatch import fnmatchcase
import lzma
import os
from pathlib import Path
import plistlib
import stat
import struct
import sys
import xml.etree.ElementTree as ET
import zlib

source, destination, allowance, *patterns = sys.argv[1:]
limit = int(allowance)
out = sys.stdout.buffer
file_kinds = (stat.S_IFREG, stat.S_IFDIR, stat.S_IFLNK)

def require(condition, message):
    if not condition:
        raise ValueError(message)

def chunks():
    with open(source, "rb") as xip:
        magic, header_size, version, compressed_size, toc_size, _ = struct.unpack(
            ">4sHHQQI", xip.read(28)
        )
        require(magic == b"xar!" and version == 1 and header_size >= 28, "invalid XAR header")
        require(0 < compressed_size <= 16 << 20 and 0 < toc_size <= 64 << 20, "invalid XAR TOC size")
        xip.seek(header_size)
        decoder = zlib.decompressobj()
        xml = decoder.decompress(xip.read(compressed_size), toc_size + 1)
        require(decoder.eof and len(xml) == toc_size, "invalid XAR TOC")
        members = [entry for entry in ET.fromstring(xml).findall("./toc/file")
                   if entry.findtext("name") == "Content"]
        require(len(members) == 1, "expected one signed XAR Content")
        entry = members[0]
        offset, length = (int(entry.findtext(f"data/{field}")) for field in ("offset", "length"))
        heap = header_size + compressed_size
        require(offset >= 0 and 12 <= length <= os.fstat(xip.fileno()).st_size - heap - offset,
                "invalid XAR Content extent")
        xip.seek(heap + offset)
        magic, chunk_size = struct.unpack(">4sQ", xip.read(12))
        require(magic == b"pbzx" and 0 < chunk_size <= 32 << 20, "invalid PBZX header")
        remaining = length - 12
        while remaining:
            require(remaining >= 16, "truncated PBZX chunk header")
            raw, stored = struct.unpack(">QQ", xip.read(16))
            remaining -= 16
            require(0 < stored <= raw <= chunk_size and stored <= remaining, "invalid PBZX chunk")
            data = xip.read(stored)
            require(len(data) == stored, "truncated PBZX chunk")
            remaining -= stored
            if stored != raw:
                decoder = lzma.LZMADecompressor(format=lzma.FORMAT_XZ, memlimit=128 << 20)
                data = decoder.decompress(data, max_length=raw + 1)
                require(decoder.eof and not decoder.unused_data, "invalid PBZX XZ member")
            require(len(data) == raw, "PBZX size mismatch")
            yield data

class Stream:
    def __init__(self):
        self.chunks = iter(chunks())
        self.buffer = memoryview(b"")

    def transfer(self, size, write):
        while size:
            if not self.buffer:
                self.buffer = memoryview(next(self.chunks, b""))
                require(self.buffer, "truncated odc archive")
            length = min(size, len(self.buffer))
            if write is not None:
                write(self.buffer[:length])
            self.buffer = self.buffer[length:]
            size -= length

    def read(self, size):
        result = bytearray()
        self.transfer(size, result.extend)
        return bytes(result)

def entries(stream):
    while True:
        header = stream.read(76)
        require(header[:6] == b"070707", "expected odc CPIO")
        namesize = int(header[59:65], 8)
        require(1 < namesize <= 4096, "invalid odc name size")
        name = stream.read(namesize)
        require(name[-1:] == b"\0" and b"\0" not in name[:-1], "invalid odc name")
        path = os.fsdecode(name[:-1]).removeprefix("./")
        size = int(header[65:76], 8)
        if path == "TRAILER!!!":
            require(size == 0, "invalid odc trailer")
            return header
        require(path == "." or all(part not in ("", ".", "..") for part in path.split("/")),
                "invalid odc path")
        kind = stat.S_IFMT(int(header[18:24], 8))
        yield header, path, size, kind

def selected(path):
    return any(fnmatchcase(path, pattern) for pattern in patterns)

def index():
    stream = Stream()
    originals = {}
    groups = {}
    expected = {}
    metadata = set()
    reserved = 0
    for header, path, size, kind in entries(stream):
        key = header[6:18]
        if kind == stat.S_IFREG:
            first, first_size = originals.setdefault(key, (path, size))
        if selected(path):
            require(kind in file_kinds and path not in expected, "invalid selected CPIO member")
            if kind == stat.S_IFREG:
                names = groups.setdefault(key, [])
                if not names:
                    reserved += first_size
                # GNU odc cpio links to an earlier entry. Relocate the data
                # member to the first selected name if the original is excluded.
                require(path == first or size == 0 or size == first_size, "invalid odc hardlink")
                names.append(path)
                expected[path] = (kind, first_size, key)
            else:
                reserved += size
                expected[path] = (kind, size, None)
            reserved += 8192
            require(reserved <= limit, "selected CPIO footprint exceeds budget")
        if fnmatchcase(path, "Xcode*.app/Contents/version.plist"):
            require(kind == stat.S_IFREG and 0 < size <= 1 << 20, "invalid Xcode version metadata")
            version = plistlib.loads(stream.read(size))
            require((version.get("CFBundleShortVersionString"), version.get("ProductBuildVersion"))
                    == ("27.2", "27B52"), "unexpected Xcode release")
            metadata.add(path.split("/")[0])
        else:
            stream.transfer(size, None)
    require(len(metadata) == 1 and expected, "missing Xcode metadata or selected files")
    app = next(iter(metadata))
    require(all(path.startswith(app + "/Contents/") for path in expected), "unexpected Xcode app root")
    return groups, expected, reserved

def emit(header, path, size):
    name = os.fsencode(path) + b"\0"
    out.write(header[:59] + f"{len(name):06o}{size:011o}".encode() + name)

def extract(groups):
    stream = Stream()
    archive = entries(stream)
    emitted = set()
    while True:
        try:
            header, path, size, kind = next(archive)
        except StopIteration as trailer:
            emit(trailer.value, "TRAILER!!!", 0)
            return
        key = header[6:18]
        if kind == stat.S_IFREG and key in groups:
            names = groups[key]
            header = header[:36] + (b"000002" if len(names) > 1 else b"000001") + header[42:]
            if key not in emitted:
                emitted.add(key)
                emit(header, names[0], size)
                stream.transfer(size, out.write)
                continue
            if path != names[0] and selected(path):
                emit(header, path, 0)
        elif selected(path):
            emit(header, path, size)
            stream.transfer(size, out.write)
            continue
        stream.transfer(size, None)

try:
    groups, expected, reserved = index()
    with open(Path(destination) / "selected-bytes", "w") as metric:
        print(reserved, file=metric)
    # The shell verifier checks CPIO's output against the selected inventory.
    with open(Path(destination) / "selected.tsv", "wb") as inventory:
        for path, (kind, size, key) in expected.items():
            name = os.fsencode(path)
            require(b"\n" not in name and b"\t" not in name, "unsupported selected path")
            inventory.write(f"{kind}\t{size}\t".encode() + (key or b"-") + b"\t" + name + b"\n")
    extract(groups)
except (ValueError, OSError, struct.error, ET.ParseError, lzma.LZMAError):
    raise SystemExit("Signed XIP Content extraction failed")
PY
}

[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_OS:-} == Linux &&
   ${RUNNER_ENVIRONMENT:-} == github-hosted &&
   ${GITHUB_REPOSITORY:-} == ios-linux/ios-linux-qualification &&
   ${GITHUB_REF:-} == refs/heads/main ]] || die 'Run from the trusted qualification Actions workflow.'
[[ ${XCODE_XIP_SHA256:-} =~ ^[0-9a-f]{64}$ ]] || die 'Set the independently recorded XIP SHA-256.'
[[ ${GITHUB_RUN_ID:-} =~ ^[0-9]+$ && ${GITHUB_RUN_ATTEMPT:-} =~ ^[0-9]+$ ]] || die 'Missing Actions run identity.'
case "$OPERATION" in
  ingest|ingest-and-publish|promote) ;;
  *) die 'Unknown operation.' ;;
esac
if [[ "$OPERATION" != ingest ]]; then
  [[ ${EXPECTED_TARGET:-} == absent || ${EXPECTED_TARGET:-} =~ ^sha256:[0-9a-f]{64}$ ]] ||
    die 'Publishing requires the expected current tag digest, or absent for a first seed.'
fi

target_package=qualification-xcode-27.2-27b52-arm64
target="ghcr.io/ios-linux/$target_package"
stable=sealed-ios-xctrunner
artifact_type=application/vnd.ios-linux.qualification.encrypted-input.v1
xip_name=Xcode_27.2.xip
source_blob="$xip_name.age"
work=$(mktemp -d "${RUNNER_TEMP:?}/xcode-ingest.XXXXXX")
ephemeral=
cleanup() {
  rm -rf -- "$work"
  if [[ -n "$ephemeral" ]]; then sudo rm -rf -- "$ephemeral"; fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir "$work/tmp"
export TMPDIR="$work/tmp"
start=$SECONDS
log="$work/step.log"
registry="$work/registry.json"
anonymous="$work/anonymous.json"
printf '{}\n' > "$anonymous"
: "${GH_TOKEN:?}" "${GITHUB_ACTOR:?}"
printf '%s' "$GH_TOKEN" | oras login --registry-config "$registry" --username "$GITHUB_ACTOR" \
  --password-stdin ghcr.io > "$log" 2>&1 || die 'GHCR login failed.'

private_package() {
  [[ $(gh api "orgs/ios-linux/packages/container/$1" --jq .visibility 2>"$log") == private ]]
}

deny_anonymous() {
  if oras manifest fetch --registry-config "$anonymous" "$1" > /dev/null 2>"$log"; then
    die 'GHCR allowed anonymous access.'
  fi
  grep -Eiq 'unauthorized|denied|401|403' "$log" || die 'Could not confirm anonymous GHCR denial.'
}

ensure_private_destination() {
  if ! private_package "$target_package"; then
    # A first publish can create the package. Only synthetic bytes may be used
    # before its actual visibility is confirmed.
    [[ "${EXPECTED_TARGET:-}" == absent || "$OPERATION" == ingest ]] ||
      die 'Destination must be an existing private package for replacement.'
    grep -Eq 'HTTP 404' "$log" || die 'Destination is not confirmed private.'
    local probe="visibility-probe-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
    printf 'Synthetic registry visibility probe\n' > "$work/probe.txt"
    (cd "$work" && oras push --registry-config "$registry" --artifact-type \
      application/vnd.ios-linux.qualification.probe.v1 "$target:$probe" probe.txt:text/plain) \
      > "$log" 2>&1 || die 'Could not initialize the private package.'
    private_package "$target_package" || die 'Destination is not private.'
    deny_anonymous "$target:$probe"
  else
    # Tags may be absent in a private package. Verify denial independently
    # against the repository's tag-list endpoint, which has no tag dependency.
    if oras repo tags --registry-config "$anonymous" "$target" > /dev/null 2>"$log"; then
      die 'GHCR allowed anonymous tag listing.'
    fi
    grep -Eiq 'unauthorized|denied|401|403' "$log" || die 'Could not confirm anonymous GHCR denial.'
  fi
}

resolve_stable() {
  local digest
  if digest=$(oras resolve --registry-config "$registry" "$target:$stable" 2>"$log"); then
    [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || die 'Invalid registry digest.'
    printf '%s\n' "$digest"
  else
    grep -Eiq 'manifest unknown|(^|[^0-9])404([^0-9]|$)|: not found[[:space:]]*$' "$log" ||
      die 'Could not resolve the current destination tag.'
    printf '%s\n' absent
  fi
}

ensure_private_destination

if [[ "$OPERATION" != promote ]]; then
  [[ $(uname -m) == x86_64 ]] || die 'The draft pins x86-64 Linux verifier binaries.'
  gib=$((1024 ** 3))
  xip_limit=$((16 * gib))
  selected_limit=$((16 * gib))
  layer_limit=10000000000
  reserve=$((2 * gib))
  xip_dir="$work"
  seal_dir="$work"
  root_required=$((xip_limit + selected_limit + reserve))
  # /mnt is optional. Use it only when backed by a distinct filesystem,
  # and leave headroom for the runner's own files.
  if mountpoint -q /mnt && [[ $(stat -c %d /mnt) != "$(stat -c %d "$work")" ]]; then
    mnt_available=$(free_bytes /mnt)
    if (( mnt_available >= reserve + gib )); then
      ephemeral=$(sudo mktemp -d /mnt/xcode-ingest.XXXXXX)
      sudo chown "$(id -u):$(id -g)" "$ephemeral"
      mkdir "$ephemeral/tmp"
      export TMPDIR="$ephemeral/tmp"
      if (( mnt_available >= xip_limit + reserve )); then
        xip_dir="$ephemeral"
        root_required=$((selected_limit + layer_limit + reserve))
      elif (( mnt_available >= layer_limit + reserve )); then
        seal_dir="$ephemeral"
      fi
    fi
  fi
  root_available=$(free_bytes "$work")
  printf 'stage_root_available_bytes=%s stage_root_required_bytes=%s mnt_available_bytes=%s\n' \
    "$root_available" "$root_required" "${mnt_available:-0}"
  (( root_available >= root_required )) || die 'Insufficient disk space after standard runner cleanup.'

  : "${INGEST_TOOLS:?}" "${AGE_RECIPIENT:?}"
  [[ "$AGE_RECIPIENT" =~ ^age1[0-9a-z]+$ ]] || die 'Set the approved public age recipient.'
  age="$INGEST_TOOLS/age/age"
  for tool in "$age" "$INGEST_TOOLS/macospkg" "$INGEST_TOOLS/x86sim"; do
    [[ -x "$tool" ]] || die 'A pinned prerequisite tool is missing.'
  done

  xip="$xip_dir/$xip_name"
  decrypt_source() {
    "$age" --decrypt --identity /dev/fd/3 3<<< "$source_identity"
  }
  write_xip() (
    ulimit -f "$((xip_limit / 1024))"
    cat > "$xip"
  )
  source_url=${XCODE_XIP_URL:-}
  source_identity=${XCODE_XIP_SOURCE_AGE_IDENTITY:-}
  unset XCODE_XIP_URL XCODE_XIP_SOURCE_AGE_IDENTITY
  [[ "$SOURCE_KIND" == url || -n "$source_identity" ]] || die 'Set the dedicated source age identity.'
  case "$SOURCE_KIND" in
    url)
      [[ "$source_url" == https://* && "$source_url" != *[$'\r\n"\\']* ]] ||
        die 'Set XCODE_XIP_URL to an authorized, short-lived HTTPS download URL.'
      printf 'url = "%s"\n' "$source_url" | curl -q --config - --fail --silent --show-error \
        --location --proto '=https' --proto-redir '=https' --globoff --max-redirs 3 \
        --connect-timeout 30 --max-time 2400 --retry 2 --max-filesize "$xip_limit" \
        --output "$xip" 2>"$log" ||
        die 'Private XIP download failed.'
      unset source_url
      ;;
    ghcr)
      [[ ${SOURCE_GHCR_REF:-} =~ ^ghcr\.io/ios-linux/([a-z0-9][a-z0-9._-]*)@sha256:[a-f0-9]{64}$ ]] ||
        die 'Use a same-organization, digest-pinned source package.'
      source_package="${BASH_REMATCH[1]}"
      private_package "$source_package" || die 'The source package must be private.'
      oras manifest fetch --registry-config "$registry" "$SOURCE_GHCR_REF" > "$work/source.json" 2>"$log" ||
        die 'Could not authenticate and read the source OCI manifest.'
      deny_anonymous "$SOURCE_GHCR_REF"
      source_layer=$(jq -er --arg name "$source_blob" '
        .layers | select(length == 1) | .[0] |
        select(.annotations["org.opencontainers.image.title"] == $name and
               .mediaType == "application/octet-stream") |
        .digest | select(test("^sha256:[a-f0-9]{64}$"))
      ' "$work/source.json") || die 'Source must contain one age-encrypted XIP layer.'
      [[ "sha256:$(hash "$work/source.json")" == "${SOURCE_GHCR_REF##*@}" ]] ||
        die 'Source manifest digest mismatch.'
      (oras blob fetch --registry-config "$registry" --output - "${SOURCE_GHCR_REF%@*}@$source_layer" |
        decrypt_source | write_xip) > "$log" 2>&1 ||
        die 'Encrypted source layer fetch, digest verification, or decryption failed.'
      ;;
    artifact)
      [[ ${SOURCE_RUN_ID:-} =~ ^[0-9]+$ ]] || die 'Set the private artifact run ID.'
      [[ $(gh api "repos/$GITHUB_REPOSITORY" --jq .private 2>"$log") == true ]] ||
        die 'The Actions artifact source requires a private repository.'
      artifact_id=$(gh api --paginate "repos/$GITHUB_REPOSITORY/actions/runs/$SOURCE_RUN_ID/artifacts?per_page=100" \
        --jq '.artifacts[] | select(.name == "authorized-xcode-27-2-xip-age" and (.expired | not)) | .id' \
        2>"$log") || die 'Could not list private source artifacts.'
      [[ "$artifact_id" =~ ^[0-9]+$ ]] || die 'Expected one live private source artifact.'
      (gh api "repos/$GITHUB_REPOSITORY/actions/artifacts/$artifact_id/zip" |
        bsdtar -xOf - "$source_blob" | decrypt_source | write_xip) > "$log" 2>&1 ||
        die 'Private artifact download, extraction, or decryption failed.'
      ;;
    *) die 'Choose url, ghcr, or artifact for an ingest operation.' ;;
  esac
  [[ -s "$xip" && $(stat -c %s "$xip") -le "$xip_limit" ]] ||
    die 'XIP exceeds the standard runner source budget.'
  printf 'xip_bytes=%s\n' "$(stat -c %s "$xip")"
  unset source_identity source_url
  printf 'xip_acquire_seconds=%d\n' "$((SECONDS - start))"

  step_start=$SECONDS
  [[ $(hash "$xip") == "$XCODE_XIP_SHA256" ]] || die 'XIP SHA-256 mismatch.'
  "$INGEST_TOOLS/x86sim" account verify-xip "$xip" > "$log" 2>&1 &&
    grep -q '^signature: ok (' "$log" && grep -Fxq 'Content: checksum ok' "$log" ||
    die 'The XIP Apple signature or signed Content checksum could not be verified.'
  printf 'xip_verify_seconds=%d\n' "$((SECONDS - step_start))"

  step_start=$SECONDS
  mkdir "$work/expanded" "$work/input"
  contents='Xcode*.app/Contents'
  developer="$contents/Developer"
  metadata=(Contents/Info.plist Contents/version.plist)
  for platform in iPhoneOS iPhoneSimulator MacOSX WatchOS WatchSimulator; do
    metadata+=("Contents/Developer/Platforms/$platform.platform/Info.plist")
  done
  includes=()
  for path in "${metadata[@]}"; do
    includes+=("Xcode*.app/$path")
  done
  support_paths=()
  agents=Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/Library/Xcode/Agents
  for platform in iPhoneOS iPhoneSimulator MacOSX WatchOS WatchSimulator; do
    platform_root="Contents/Developer/Platforms/$platform.platform"
    platform_dev="$platform_root/Developer"
    sdk="Xcode*.app/$platform_dev/SDKs/$platform*.sdk"
    includes+=("$sdk" "$sdk/*")
    support_paths+=("$platform_root/Library/Application Support")
    for subtree in Library/Frameworks Library/PrivateFrameworks usr/lib; do
      support_paths+=("$platform_dev/$subtree")
    done
  done
  for path in "${support_paths[@]}"; do
    includes+=("Xcode*.app/$path" "Xcode*.app/$path/*")
  done
  toolchain_path="$developer/Toolchains/XcodeDefault.xctoolchain"
  runner="$agents/XCTRunner.app"
  includes+=("$toolchain_path" "$toolchain_path/*" "Xcode*.app/$runner" "Xcode*.app/$runner/*"
             "Xcode*.app/$agents/xctest" "$contents/Resources/Packages/XcodeSystemResources.pkg")
  export -f pbzx
  LC_ALL=C bash -euo pipefail -c '
    work=$1 xip=$2 selected_limit=$3
    shift 3
    cd "$work/expanded"
    pbzx "$xip" "$work" "$selected_limit" "$@" |
      cpio -idmv --quiet --no-absolute-filenames --no-preserve-owner "$@"
  ' _ "$work" "$xip" "$selected_limit" "${includes[@]}" > "$log" 2>&1 ||
    die 'Streaming PBZX/CPIO extraction failed or exceeded the selected footprint.'
  printf 'post_extract_root_available_bytes=%s post_extract_xip_fs_available_bytes=%s\n' \
    "$(free_bytes "$work")" "$(free_bytes "$xip_dir")"
  rm -f -- "$xip"
  python3 - "$work" <<'PYVERIFY' > "$log" 2>&1 || die 'Selected CPIO output did not match its inventory.'
import os
from pathlib import Path
import stat
import sys

work = Path(sys.argv[1])
inodes = {}
with (work / "selected.tsv").open("rb") as inventory:
    for row in inventory:
        kind, size, key, path = row.rstrip(b"\n").split(b"\t", 3)
        item = (work / "expanded" / os.fsdecode(path)).lstat()
        if stat.S_IFMT(item.st_mode) != int(kind):
            raise ValueError("selected member type changed")
        if stat.S_ISLNK(item.st_mode) and item.st_size != int(size):
            raise ValueError("selected symlink size changed")
        if stat.S_ISREG(item.st_mode):
            identity = (item.st_dev, item.st_ino)
            if item.st_size != int(size) or inodes.setdefault(key, identity) != identity:
                raise ValueError("selected file size or hardlink changed")
PYVERIFY
  allocated=$(du -s -B1 "$work/expanded" | cut -f1)
  (( allocated <= selected_limit )) || die 'Selected extraction exceeded its allocated disk budget.'
  printf 'selected_budgeted_bytes=%s selected_allocated_bytes=%s\n' "$(< "$work/selected-bytes")" "$allocated"
  rm -f -- "$work/selected.tsv" "$work/selected-bytes"
  shopt -s nullglob
  apps=("$work/expanded/"*.app)
  [[ ${#apps[@]} == 1 && -d ${apps[0]} && ! -L ${apps[0]} ]] || die 'Expected one selected Xcode app.'
  cd "${apps[0]}"

  pkg=Contents/Resources/Packages/XcodeSystemResources.pkg
  test -s "$pkg" && test ! -L "$pkg" || die 'The signed resource package is missing.'
  "$INGEST_TOOLS/macospkg" --output json verify "$pkg" > "$work/pkg-verification.json" 2>"$log" ||
    die 'Resource package signature or signed member checksums failed.'
  jq -e --arg signer "${XCODE_SYSTEM_PKG_SIGNER_SHA256:-}" '
    .signed and .valid and .digestValid and .contentsValid and .trusted and
    (.rsaValid or .cmsValid) and
    ($signer == "" or .certificates[0].sha256 == $signer)
  ' "$work/pkg-verification.json" > /dev/null || die 'Resource package Apple trust or optional signer pin failed.'
  pkg_bytes=$(stat -c %s "$pkg")
  (( pkg_bytes < layer_limit )) || die 'Resource package exceeds the sealed layer budget.'
  paths=(Contents/Info.plist Contents/version.plist)
  for platform in iPhoneOS iPhoneSimulator MacOSX WatchOS WatchSimulator; do
    info="Contents/Developer/Platforms/$platform.platform/Info.plist"
    if [[ -f "$info" ]]; then paths+=("$info"); fi
  done
  for platform in iPhoneOS iPhoneSimulator; do
    sdk_dir="Contents/Developer/Platforms/$platform.platform/Developer/SDKs"
    sdk="$sdk_dir/${platform}27.2.sdk"
    versioned=("$sdk_dir/$platform"[0-9]*.sdk)
    [[ ${#versioned[@]} == 1 && -d "$sdk" && "$sdk" -ef "$sdk_dir/$platform.sdk" ]] ||
      die "Expected one $platform 27.2 SDK and its matching alias."
    for file in SDKSettings.json SDKSettings.plist usr/lib/libSystem.tbd; do
      [[ -f "$sdk/$file" && -s "$sdk/$file" ]] || die "Missing $platform SDK file: $file"
    done
    [[ -d "$sdk/System/Library/Frameworks" ]] || die "Missing $platform SDK frameworks."
    python3 - "$sdk" "$platform" <<'PYSETTINGS' || die "Invalid $platform SDK settings."
import json
from pathlib import Path
import plistlib
import sys

sdk = Path(sys.argv[1])
expected = {sys.argv[2].lower(), sdk.stem.lower()}
settings = json.loads((sdk / "SDKSettings.json").read_bytes())
plist = plistlib.loads((sdk / "SDKSettings.plist").read_bytes())
if (str(settings.get("Version")) != "27.2"
        or any(doc["CanonicalName"].lower() not in expected for doc in (settings, plist))):
    raise SystemExit(1)
PYSETTINGS
    paths+=("$sdk_dir"/"$platform"*.sdk)
  done
  for platform in MacOSX WatchOS WatchSimulator; do
    sdk_dir="Contents/Developer/Platforms/$platform.platform/Developer/SDKs"
    if [[ -d "$sdk_dir" ]]; then
      opt_sdks=("$sdk_dir"/"$platform"*.sdk)
      if (( ${#opt_sdks[@]} > 0 )); then
        paths+=("${opt_sdks[@]}")
      fi
    fi
  done
  for path in "${support_paths[@]}"; do
    if [[ -d "$path" ]]; then paths+=("$path"); fi
  done
  sim_lib=Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/Library
  for path in Frameworks/XCTest.framework PrivateFrameworks/XCTestCore.framework; do
    [[ -d "$sim_lib/$path" ]] || die "Missing simulator XCTest support: $path"
  done
  if [[ -f "$agents/xctest" ]]; then paths+=("$agents/xctest"); fi
  toolchain=Contents/Developer/Toolchains/XcodeDefault.xctoolchain
  runner_binary=$(python3 - "$runner" <<'PY' 2>"$log"
import plistlib
from pathlib import Path
import sys

app = Path(sys.argv[1])
for plist in [app / "Info.plist", app / "Contents/Info.plist"]:
    if plist.is_file():
        with plist.open("rb") as stream:
            executable = plistlib.load(stream)["CFBundleExecutable"]
        if Path(executable).name != executable or executable in ("", ".", ".."):
            raise SystemExit(1)
        binary_dir = app if plist.parent == app else plist.parent / "MacOS"
        print(binary_dir / executable)
        break
else:
    raise SystemExit(1)
PY
  ) || die 'The XCTest runner template metadata is missing or invalid.'
  for binary in "$runner_binary" "$toolchain/usr/bin/clang"; do
    description=$(LC_ALL=C file -bL -- "$binary")
    [[ "$description" == *Mach-O* && "$description" =~ (^|[^[:alnum:]_])arm64([^[:alnum:]_]|$) ]] ||
      die 'The expected Apple arm64 Mach-O slice is missing.'
  done
  [[ -d "$toolchain/usr/lib/clang" ]] || die 'Clang toolchain resources are missing.'
  for header in float.h stddef.h; do
    file="$toolchain/usr/lib/swift/clang/include/$header"
    [[ -f "$file" && -s "$file" && -r "$file" ]] || die "Missing Apple Clang builtin header: $header"
  done
  paths+=("$runner" "$toolchain")
  printf 'xip_extract_and_inspect_seconds=%d\n' "$((SECONDS - step_start))"

  step_start=$SECONDS
  # Archive paths are relative to Xcode.app. GNU tar preserves symlinks and
  # records each selected hardlink group with an in-archive data member.
  archive_limit=$((layer_limit - pkg_bytes))
  bash -euo pipefail -c '
    ulimit -f "$1"
    archive=$2
    shift 2
    tar -cf - -- "$@" | zstd -q -T3 -9 -o "$archive"
  ' _ "$((archive_limit / 1024))" "$work/input/xcode-sdk-input.tar.zst" "${paths[@]}" > "$log" 2>&1 ||
    die 'Component archive creation failed or exceeded the layer budget.'
  printf 'sdk_archive_bytes=%s resource_pkg_bytes=%s post_archive_root_available_bytes=%s\n' \
    "$(stat -c %s "$work/input/xcode-sdk-input.tar.zst")" "$pkg_bytes" "$(free_bytes "$work")"
  mv -- "$pkg" "$work/input/XcodeSystemResources.pkg"
  cd "$work/input"
  rm -rf -- "$work/expanded"
  sha256sum XcodeSystemResources.pkg > package.sha256
  sha256sum xcode-sdk-input.tar.zst > sdk.sha256
  sha256sum --check --status package.sha256 sdk.sha256 || die 'Staged digests failed self-check.'
  jq -n --arg pkg "$(cut -d ' ' -f 1 package.sha256)" --arg sdk "$(cut -d ' ' -f 1 sdk.sha256)" \
    --arg xip "$XCODE_XIP_SHA256" --arg host "$(uname -m)" --arg date "$(date -u +%FT%TZ)" '{
      xcode_version:"27.2", xcode_build:"27B52", host_arch:"arm64",
      xctrunner_included:true, package_sha256:$pkg, sdk_sha256:$sdk,
      source_xip_sha256:$xip, staged_at_utc:$date, ingestion_host_arch:$host,
      toolchain_scope:"full", sdk_scope:"ios-only"
    }' > manifest.json

  bash -euo pipefail -c '
    ulimit -f "$1"
    zip -q -0 - XcodeSystemResources.pkg package.sha256 xcode-sdk-input.tar.zst sdk.sha256 manifest.json |
      "$2" --encrypt --recipient "$3" --output "$4"
  ' _ "$((layer_limit / 1024))" "$age" "$AGE_RECIPIENT" "$seal_dir/inputs.zip.age" > "$log" 2>&1 ||
    die 'Component sealing failed or exceeded the layer budget.'
  printf 'post_seal_root_available_bytes=%s post_seal_output_fs_available_bytes=%s\n' \
    "$(free_bytes "$work")" "$(free_bytes "$seal_dir")"
  cd "$seal_dir"
  rm -rf -- "$work/input" "$work/pkg-verification.json"
  blob_bytes=$(stat -c %s inputs.zip.age)
  (( blob_bytes > 0 && blob_bytes < 10000000000 )) || die 'Encrypted layer exceeds the GHCR single-layer policy.'
  blob_digest="sha256:$(hash inputs.zip.age)"
  printf 'seal_seconds=%d encrypted_bytes=%s\n' "$((SECONDS - step_start))" "$blob_bytes"

  step_start=$SECONDS
  private_package "$target_package" || die 'Destination must remain private at publication.'
  candidate="linux-xip-${XCODE_XIP_SHA256:0:16}-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
  oras push --registry-config "$registry" --artifact-type "$artifact_type" \
    --annotation "io.ios-linux.xcode.source.sha256=$XCODE_XIP_SHA256" \
    --annotation io.ios-linux.xcode.sdk.scope=ios-only \
    "$target:$candidate" inputs.zip.age:application/octet-stream > "$log" 2>&1 ||
    die 'Ciphertext publication failed.'
  digest=$(oras resolve --registry-config "$registry" "$target:$candidate" 2>"$log") ||
    die 'Could not resolve the candidate digest.'
else
  digest=${CANDIDATE_DIGEST:-}
fi

[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || die 'A valid candidate manifest digest is required.'
ref="$target@$digest"
private_package "$target_package" || die 'The destination package must remain private.'
deny_anonymous "$ref"
oras manifest fetch --registry-config "$registry" --output "$work/destination.json" "$ref" > "$log" 2>&1 ||
  die 'Candidate manifest fetch failed.'
[[ "sha256:$(hash "$work/destination.json")" == "$digest" ]] || die 'Candidate manifest digest mismatch.'
jq -e --arg scope "$artifact_type" --arg xip "$XCODE_XIP_SHA256" --arg blob "${blob_digest:-}" '
  .artifactType == $scope and .annotations["io.ios-linux.xcode.source.sha256"] == $xip and
  .annotations["io.ios-linux.xcode.sdk.scope"] == "ios-only" and
  (.layers | length == 1) and
  (.layers[0] |
    .annotations["org.opencontainers.image.title"] == "inputs.zip.age" and
    .mediaType == "application/octet-stream" and
    .size > 0 and .size < 10000000000 and
    (.digest | test("^sha256:[0-9a-f]{64}$")) and
    ($blob == "" or .digest == $blob))
' "$work/destination.json" > /dev/null || die 'Candidate manifest does not match the sealed component contract.'

if [[ "$OPERATION" != ingest ]]; then
  current=$(resolve_stable)
  [[ "$current" == "$EXPECTED_TARGET" || "$current" == "$digest" ]] ||
    die 'The destination tag changed. Resolve its current digest before replacing it.'
  if [[ "$current" != "$digest" ]]; then
    if [[ "$current" != absent ]]; then
      oras tag --registry-config "$registry" "$target@$current" "retained-ios-${current#sha256:}" \
        > "$log" 2>&1 || die 'Could not retain the previous immutable version.'
    fi
    [[ $(resolve_stable) == "$current" ]] || die 'The destination tag changed during promotion.'
    oras tag --registry-config "$registry" "$ref" "$stable" > "$log" 2>&1 ||
      die 'Could not assign the persistent tag.'
  fi
  [[ $(resolve_stable) == "$digest" ]] || die 'Persistent tag has the wrong digest after promotion.'
  private_package "$target_package" || die 'Destination visibility changed after promotion.'
  deny_anonymous "$target:$stable"
  printf 'persistent_tag=%s:%s\n' "$target" "$stable"
fi

if [[ "$OPERATION" != promote ]]; then printf 'publish_seconds=%d\n' "$((SECONDS - step_start))"; fi
printf 'encrypted_private_input=%s\n' "$ref"
printf 'total_seconds=%d\n' "$((SECONDS - start))"
printf 'ref=%s\n' "$ref" >> "$GITHUB_OUTPUT"
