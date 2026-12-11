#!/bin/bash

set -euo pipefail

no_sdk=0
if [[ "${1:-}" == "--no-sdk" ]]; then
    no_sdk=1
    shift
fi

xcode_path="${XTL_TEST_XCODE_APP:-}"

if [[ "$no_sdk" -eq 0 ]]; then
    if [[ -z "$xcode_path" && $(uname -s) == "Darwin" ]]; then
        xcode_path="$(dirname $(dirname $(/usr/bin/xcode-select -p)))"
    fi

    if [[ -z "$xcode_path" && -d /usr/local/share/Xcode.app ]]; then
        xcode_path="/usr/local/share/Xcode.app"
    fi

    if [[ -z "$xcode_path" ]]; then
        echo "Xcode.app not found. Please set XTL_TEST_XCODE_APP (or pass --no-sdk for the public Linux smoke suite)."
        exit 1
    fi

    export XTL_TEST_XCODE_APP="$xcode_path"
fi

if [[ -z "${XTL_TEST_ENV:-}" ]]; then
    echo "Running"

    if [[ "$no_sdk" -eq 1 ]]; then
        exec docker compose run --build --rm -T -e XTL_CI=1 \
            xtool-test bash -c \
            "./integration-tests/run.sh --no-sdk"
    else
        exec docker compose run --build --rm -T -e XTL_CI=1 \
            -e XTL_TEST_XCODE_APP=/usr/local/share/Xcode.app \
            -v "$xcode_path":/usr/local/share/Xcode.app:ro \
            xtool-test bash -c \
            "./integration-tests/run.sh"
    fi
fi

cd "$(dirname "$0")/.."

project_dir="$PWD"

swift build --product xtool
swift test
ln -fs "$PWD/.build/debug/xtool" /usr/local/bin/xtool
hash -r

mkdir -p /testroot
cd /testroot
export XDG_CONFIG_HOME="/testroot/config"

if [[ "$no_sdk" -eq 1 ]]; then
    echo "Running public smoke tests (no Apple SDK)..."
    bats --filter "can run xtool" "$project_dir/integration-tests/suite"
    echo "Verifying project scaffolding..."
    xtool new --skip-setup SmokeApp
    test -f SmokeApp/Package.swift
    test -f SmokeApp/xtool.yml
    echo "Public Linux smoke integration passed."
    exit 0
fi

command -v llvm-objdump >/dev/null 2>&1 || {
    echo "llvm-objdump is required for full integration tests." >&2
    exit 1
}

echo "Installing SDK"
xtool sdk install --slim "$XTL_TEST_XCODE_APP"

echo "Running tests..."
bats "$project_dir/integration-tests/suite"
