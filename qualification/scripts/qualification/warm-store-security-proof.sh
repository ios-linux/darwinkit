#!/usr/bin/env bash
set -euo pipefail
umask 077
start_ms=$(date +%s%3N)

. /etc/os-release
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted &&
   "$ID" == ubuntu && "$VERSION_ID" == 24.04 && $(uname -m) == x86_64 ]]

root="$(realpath -e -- "${RUNNER_TEMP:?}")/warm-store-proof"
transient="$root/transient"
service="$transient/service"
readers="$transient/readers"
receipts="$root/receipts"
store="$root/ciphertext-store"
appimage="$root/cached.AppImage"
container="warm-store-proof-${GITHUB_RUN_ID:?}-${GITHUB_RUN_ATTEMPT:?}"
setup="${GITHUB_WORKSPACE:?}/scripts/setup"
age="$root/tools/age/age"
keygen="$root/tools/age/age-keygen"
decrypt="$setup/decrypt-xcode-component.sh"
media_type=application/vnd.ios-linux.qualification.encrypted-input.v1

manifest() {
  local operation=$1
  shift
  bash "$setup/store-cleanup-manifest.sh" "$operation" "$transient" "$@"
}

sha() {
  local result
  result=$(sha256sum -- "$1") || return
  printf '%s\n' "${result%% *}"
}

repository() {
  printf '127.0.0.1:%s/synthetic-component\n' "$(< "$receipts/port")"
}

elapsed_ms() {
  printf '%s\n' "$(( $(date +%s%3N) - start_ms ))"
}

registry() {
  local work=$1 command=$2
  shift 2
  oras "$command" --ca-file "$service/tls.crt" --registry-config "$work/registry.json" "$@"
}

login() {
  local work=$1 host
  host=$(repository)
  registry "$work" login --username proof --password-stdin "${host%/*}" \
    < "$service/password" > /dev/null
}

push() {
  local work=$1 tag=$2 repo
  repo=$(repository)
  (cd "$work"
   registry "$work" push --artifact-type "$media_type" "$repo:$tag" \
     inputs.zip.age:application/octet-stream > /dev/null) || return
  registry "$work" resolve "$repo:$tag"
}

pull() {
  local work=$1 ref=$2 repo
  repo=$(repository)
  rm -f -- "$work/inputs.zip.age"
  registry "$work" pull --output "$work" "$repo@$ref" > /dev/null
  [[ -s "$work/inputs.zip.age" ]]
}

verify_archive() {
  local archive=$1 unpacked=$2
  unzip -q "$archive" dummy.bin dummy.sha256 manifest.json -d "$unpacked"
  (cd "$unpacked"
   sha256sum --check --status dummy.sha256
   jq -e '.version == "synthetic-1.0" and .build == "fixture-1" and
          .arch == "arm64" and .synthetic == true' manifest.json > /dev/null)
}

snapshot_store() {
  (cd "$store"
   find . -type f -print0 | sort -z | xargs -0r sha256sum)
}

prepare() {
  mkdir -- "$root"
  mkdir -- "$transient" "$receipts" "$store"
  manifest register service readers seed
  trap 'exit 130' INT
  trap 'exit 143' TERM
  trap 'manifest clean seed || exit 1' EXIT
  seed="$transient/seed"
  mkdir -- "$service" "$readers" "$seed" "$seed/tmp"
  export TMPDIR="$seed/tmp"
  bash "$setup/qualification-age.sh" "$root/tools"
  if ! command -v htpasswd >/dev/null; then
    sudo apt-get -o Acquire::Retries=3 update -qq
    sudo apt-get -o Acquire::Retries=3 install -y --no-install-recommends apache2-utils
  fi

  openssl rand -hex 32 > "$service/password"
  htpasswd -niB proof < "$service/password" > "$service/htpasswd"
  openssl req -x509 -newkey rsa:2048 -noenc -days 1 -subj /CN=127.0.0.1 \
    -addext subjectAltName=IP:127.0.0.1 \
    -keyout "$service/tls.key" -out "$service/tls.crt" 2> "$service/tls.log"
  docker run --detach --name "$container" --user "$(id -u):$(id -g)" \
    --publish '127.0.0.1::5000' \
    --volume "$store:/var/lib/registry" --volume "$service:/proof:ro" \
    -e REGISTRY_STORAGE_FILESYSTEM_ROOTDIRECTORY=/var/lib/registry \
    -e REGISTRY_AUTH=htpasswd -e REGISTRY_AUTH_HTPASSWD_REALM=synthetic \
    -e REGISTRY_AUTH_HTPASSWD_PATH=/proof/htpasswd \
    -e REGISTRY_HTTP_TLS_CERTIFICATE=/proof/tls.crt -e REGISTRY_HTTP_TLS_KEY=/proof/tls.key \
    docker.io/library/registry@sha256:0048f150f897f13caeb4874e7a9c581792c6a7a101f60b024ddec7d81835cf89 \
    > /dev/null
  address=$(docker port "$container" 5000/tcp)
  [[ "$address" =~ ^127\.0\.0\.1:([0-9]+)$ ]]
  printf '%s\n' "${BASH_REMATCH[1]}" > "$receipts/port"
  curl --silent --show-error --noproxy '*' --retry 10 --retry-connrefused --max-time 3 \
    --cacert "$service/tls.crt" "https://$address/v2/" > /dev/null

  "$keygen" -o "$readers/old" 2> "$readers/keygen.log"
  "$keygen" -o "$readers/new" 2>> "$readers/keygen.log"
  # A stored ZIP spans multiple age chunks so tail tampering exercises partial output.
  (cd "$seed"
   dd if=/dev/zero of=dummy.bin bs=65536 count=3 status=none
   sha256sum dummy.bin > dummy.sha256
   printf '%s\n' '{"version":"synthetic-1.0","build":"fixture-1","arch":"arm64","synthetic":true}' > manifest.json
   zip -q -0 artifact.zip dummy.bin dummy.sha256 manifest.json)
  sha "$seed/artifact.zip" > "$receipts/zip.sha"
  "$age" --encrypt --recipient "$("$keygen" -y "$readers/old")" \
    --output "$seed/inputs.zip.age" "$seed/artifact.zip"
  login "$seed"
  pin=$(push "$seed" sealed)
  [[ "$pin" =~ ^sha256:[0-9a-f]{64}$ ]]
  printf '%s\n' "$pin" > "$receipts/original"
  status=$(curl --silent --show-error --noproxy '*' --max-time 5 --cacert "$service/tls.crt" \
    --output /dev/null --write-out '%{http_code}' "https://$address/v2/synthetic-component/manifests/$pin")
  [[ "$status" == 401 ]] # The authenticated push/resolve used this same repository.
  printf 'Synthetic cache sentinel\n' > "$appimage"
  sha "$appimage" > "$receipts/appimage.sha"
  printf 'seed_ms=%d anonymous_manifest_http=401 original_digest=%s\n' "$(elapsed_ms)" "$pin"
}

consumer_exit() {
  local status=$?
  trap - EXIT
  manifest clean "$case_name-receive" || exit 1
  printf '%s\n' "$status" > "$receipts/$case_name.exit"
  printf 'case=%s exit=%d receive_cleanup=verified\n' "$case_name" "$status"
  exit "$status"
}

consume() {
  case_name=$1
  case "$case_name" in normal|failure|sigterm) ;; *) exit 2 ;; esac
  work="$transient/$case_name-receive"
  installing="$transient/$case_name-installing"
  installed="$transient/$case_name-installed"
  manifest register "$case_name-receive" "$case_name-installing" "$case_name-installed"
  trap consumer_exit EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  mkdir -- "$work" "$work/tmp" "$installing"
  export TMPDIR="$work/tmp"
  cp -- "$readers/old" "$work/identity.txt"
  login "$work"
  pull "$work" "$(< "$receipts/original")"
  bash "$decrypt" "$age" "$work/identity.txt" "$work/inputs.zip.age" \
    "$work/artifact.zip" "$(< "$receipts/zip.sha")"
  verify_archive "$work/artifact.zip" "$work/unpacked"

  # Install on runner disk so cleanup has both a cross-step output and an
  # interrupted install to remove. Keep the AppImage outside this manifest.
  mkdir -- "$installed"
  install -m 600 "$work/unpacked/dummy.bin" "$installed/dummy.bin"
  cmp -s "$work/unpacked/dummy.bin" "$installed/dummy.bin"
  sha "$installed/dummy.bin" > "$receipts/$case_name.installed.sha"
  head -c 64 "$work/artifact.zip" > "$installing/component.partial"
  for path in "$work"/{identity.txt,registry.json,inputs.zip.age,artifact.zip,unpacked/dummy.bin} \
    "$installing/component.partial" "$installed/dummy.bin"; do
    [[ -s "$path" ]]
  done
  printf '%s\n' ready > "$receipts/$case_name.checkpoint"
  printf 'warm_case=%s receive_unpack_install_ms=%d\n' "$case_name" "$(elapsed_ms)"
  case "$case_name" in
    normal) manifest clean "$case_name-installing" ;;
    failure) exit 42 ;;
    sigterm) kill -TERM "$BASHPID"; exit 99 ;;
  esac
}

open_as() {
  bash "$decrypt" "$age" "$readers/$1" "$work/inputs.zip.age" "$work/artifact.zip" "$2"
}

expect_rejection() {
  local expected=$1 reader=$2 digest=$3 status=0
  rm -f -- "$work/artifact.zip"
  open_as "$reader" "$digest" 2> "$work/rejection.log" || status=$?
  [[ "$status" == "$expected" && ! -e "$work/artifact.zip" && ! -e "$work/artifact.zip.partial" ]]
}

rotate() {
  work="$transient/rotation"
  manifest register rotation
  trap 'exit 130' INT
  trap 'exit 143' TERM
  trap 'manifest clean rotation || exit 1' EXIT
  mkdir -- "$work" "$work/tmp"
  export TMPDIR="$work/tmp"
  login "$work"
  repo=$(repository)
  original=$(< "$receipts/original")
  zip_sha=$(< "$receipts/zip.sha")
  printf -v wrong_sha '%064d' 0
  [[ "$wrong_sha" != "$zip_sha" ]]
  old_recipient=$("$keygen" -y "$readers/old")
  new_recipient=$("$keygen" -y "$readers/new")
  [[ "$old_recipient" != "$new_recipient" ]]

  pull "$work" "$original"
  open_as old "$zip_sha"
  rm -- "$work/inputs.zip.age"
  "$age" --encrypt -r "$old_recipient" -r "$new_recipient" \
    -o "$work/inputs.zip.age" "$work/artifact.zip"
  overlap=$(push "$work" overlap)
  [[ "$overlap" =~ ^sha256:[0-9a-f]{64}$ ]]
  pull "$work" "$overlap"
  open_as old "$zip_sha"
  open_as new "$zip_sha"
  expect_rejection 75 new "$wrong_sha"
  # Change the final authentication byte after a successful OCI digest check.
  python3 - "$work/inputs.zip.age" <<'PY'
from pathlib import Path
import sys

ciphertext = Path(sys.argv[1])
data = bytearray(ciphertext.read_bytes())
assert len(data) > 2 * 65536
data[-1] ^= 1
ciphertext.write_bytes(data)
PY
  expect_rejection 74 new "$zip_sha"
  pull "$work" "$overlap"
  open_as new "$zip_sha"

  rm -- "$work/inputs.zip.age"
  "$age" --encrypt -r "$new_recipient" -o "$work/inputs.zip.age" "$work/artifact.zip"
  cutover=$(push "$work" candidate)
  [[ "$cutover" =~ ^sha256:[0-9a-f]{64}$ ]]
  [[ "$original" != "$cutover" && "$overlap" != "$cutover" && "$original" != "$overlap" ]]
  [[ "$(registry "$work" resolve "$repo:sealed")" == "$original" ]]
  registry "$work" tag "$repo@$original" "retained-${original#sha256:}" > /dev/null
  registry "$work" tag "$repo@$cutover" sealed > /dev/null
  [[ "$(registry "$work" resolve "$repo:sealed")" == "$cutover" ]]
  pull "$work" "$cutover"
  open_as new "$zip_sha"
  expect_rejection 74 old "$zip_sha"

  [[ "$(registry "$work" resolve "$repo:retained-${original#sha256:}")" == "$original" ]]
  [[ "$(registry "$work" resolve "$repo:overlap")" == "$overlap" ]]
  pull "$work" "$original"
  open_as old "$zip_sha"
  pull "$work" "$overlap"
  open_as old "$zip_sha"
  open_as new "$zip_sha"
  snapshot_store > "$receipts/store.sha256"
  [[ -s "$receipts/store.sha256" ]]
  printf 'rotation_and_recovery_ms=%d overlap_digest=%s cutover_digest=%s controls=verified\n' \
    "$(elapsed_ms)" "$overlap" "$cutover"
}

finish_cleanup() {
  local status=$? remaining
  trap - EXIT
  if docker container inspect "$container" >/dev/null 2>&1; then
    docker rm --force --volumes "$container" > /dev/null || status=1
  elif [[ -f "$receipts/port" ]]; then
    echo '::error::The disposable registry could not be inspected for removal.'
    status=1
  fi
  if [[ -d "$transient" ]]; then
    manifest clean || status=1
    if remaining=$(find "$transient" -mindepth 1 -maxdepth 1 ! -name .cleanup-manifest -print -quit) &&
      [[ -z "$remaining" ]]; then
      echo 'always_cleanup=verified transient_entries=0'
    else
      echo '::error::A transient file or directory remains.'
      status=1
    fi
  else
    status=1
  fi
  if [[ -s "$receipts/store.sha256" ]] && snapshot_store | cmp -s "$receipts/store.sha256" - &&
    [[ -s "$appimage" && -s "$receipts/appimage.sha" &&
       "$(sha "$appimage")" == "$(< "$receipts/appimage.sha")" ]]; then
    echo 'retained_ciphertext_and_cached_appimage=unchanged'
  else
    echo '::error::Missing or changed retained store or AppImage evidence.'
    status=1
  fi
  exit "$status"
}

finish() {
  trap finish_cleanup EXIT
  [[ "$NORMAL_OUTCOME" == success && "$FAILURE_OUTCOME" == failure && "$SIGNAL_OUTCOME" == failure ]]
  [[ ! -e "$transient/seed" && ! -e "$transient/rotation" ]]
  for expected in normal:0 failure:42 sigterm:143; do
    case_name=${expected%:*}
    [[ "$(< "$receipts/$case_name.checkpoint")" == ready &&
       "$(< "$receipts/$case_name.exit")" == "${expected#*:}" ]]
    [[ ! -e "$transient/$case_name-receive" && ! -L "$transient/$case_name-receive" ]]
    installed="$transient/$case_name-installed/dummy.bin"
    [[ -s "$installed" && -s "$receipts/$case_name.installed.sha" &&
       "$(sha "$installed")" == "$(< "$receipts/$case_name.installed.sha")" ]]
  done
  [[ ! -e "$transient/normal-installing" ]]
  [[ -s "$transient/failure-installing/component.partial" && -s "$transient/sigterm-installing/component.partial" ]]
  echo 'exit_cleanup_and_cross_step_witnesses=verified'
  echo 'historical_cold_seed_run=47539808916 end_to_end_s=91 runner_job_s=79 preparation_s=68'
  echo 'historical_warm_ensure_run=47540319175 end_to_end_s=10 runner_job_s=7 check_s=2'
}

case "${1:?expected proof phase}" in
  prepare) prepare ;;
  consume) consume "${2:?expected consumer case}" ;;
  rotate) rotate ;;
  finish) finish ;;
  *) exit 2 ;;
esac
