#!/usr/bin/env bash
# darwinkit: receive the private Apple inputs (Ubuntu CI) and stage Xcode.app for xtool / x86sim.
#   receive.sh DEST_DIR      -> DEST_DIR/artifact.zip (decrypted, verified), DEST_DIR/inputs.json
# Env: DARWINKIT_APPLE_INPUTS   draft release tag holding the age-encrypted chunks (repository variable)
#      DARWINKIT_AGE_IDENTITY   age identity (repository secret)   GH_TOKEN  a token that can read draft releases
# The inputs live as assets of a DRAFT release of this repository: drafts are visible only to collaborators and to a
# GITHUB_TOKEN with contents: write; this script refuses a release that is not a draft (never published inputs).
set -euo pipefail
umask 077
dest=$1
: "${DARWINKIT_APPLE_INPUTS:?no DARWINKIT_APPLE_INPUTS release tag configured}"
: "${DARWINKIT_AGE_IDENTITY:?no DARWINKIT_AGE_IDENTITY configured}"
: "${GH_TOKEN:?}" "${GITHUB_REPOSITORY:?}"
[[ "$DARWINKIT_APPLE_INPUTS" =~ ^apple-inputs-[0-9A-Za-z._-]+$ ]]
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p -- "$dest"
work=$(mktemp -d "$dest/.receive.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
printf '%s\n' "$DARWINKIT_AGE_IDENTITY" > "$work/identity.txt"
unset DARWINKIT_AGE_IDENTITY
rel=$(gh api --paginate "repos/$GITHUB_REPOSITORY/releases?per_page=100" \
  --jq ".[] | select(.tag_name == \"$DARWINKIT_APPLE_INPUTS\") | {id, draft, assets: [.assets[] | {id, name, size}]}" | head -1)
[[ -n "$rel" ]] || { echo "::error::no release $DARWINKIT_APPLE_INPUTS (drafts need contents: write)"; exit 1; }
[[ "$(jq -r .draft <<< "$rel")" == true ]] || { echo "::error::$DARWINKIT_APPLE_INPUTS is not a draft: refusing published Apple inputs"; exit 1; }
mkdir "$work/dl"
jq -r '.assets[] | "\(.id) \(.name)"' <<< "$rel" | while read -r id name; do
  [[ "$name" =~ ^(inputs\.zip\.age\.part[0-9]{3}|SHA256SUMS|inputs\.json)$ ]] || { echo "::error::unexpected asset $name"; exit 1; }
  gh api -H 'Accept: application/octet-stream' "repos/$GITHUB_REPOSITORY/releases/assets/$id" > "$work/dl/$name"
done
(cd "$work/dl" && grep -Ex '[0-9a-f]{64}  inputs\.zip\.age\.part[0-9]{3}' SHA256SUMS | sha256sum --check --strict --quiet -)
parts=$(cd "$work/dl" && ls inputs.zip.age.part* | sort)
[[ "$(wc -l <<< "$parts")" -eq "$(grep -c . "$work/dl/SHA256SUMS")" ]] || { echo "::error::chunk set does not match SHA256SUMS"; exit 1; }
expected=$(jq -r .artifact_sha256 "$work/dl/inputs.json")
[[ "$expected" =~ ^[0-9a-f]{64}$ ]]
bash "$here/age.sh" "$work/tools" >/dev/null
(cd "$work/dl" && cat $parts) > "$work/inputs.zip.age"
rm -rf -- "$work/dl/"inputs.zip.age.part*
if ! "$work/tools/age/age" --decrypt --identity "$work/identity.txt" --output "$work/artifact.zip.partial" "$work/inputs.zip.age"; then
  echo "::error::Apple inputs authentication/decryption failed"; exit 74
fi
rm -f -- "$work/inputs.zip.age" "$work/identity.txt"
[[ "$(sha256sum "$work/artifact.zip.partial" | cut -d' ' -f1)" == "$expected" ]] || { echo "::error::decrypted artifact.zip SHA-256 mismatch"; exit 75; }
mv -f -- "$work/artifact.zip.partial" "$dest/artifact.zip"
cp "$work/dl/inputs.json" "$dest/inputs.json"
jq -c 'del(.artifact_sha256)' "$dest/inputs.json"
