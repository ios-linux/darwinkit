# Build metadata for com.x86sim.simstubd (MIG & XPC-aware guest stub daemon).
# Built strictly on Linux CI (ubuntu-24.04) via engine/build/mac-build-arm64-shims.sh
# (Linux clang + ld64.lld against staged Xcode simulator SDKs) for all 4 platforms.

PLATFORMS := ios tvos watchos xros
ENGINE_ROOT := $(abspath $(dir $(lastword $(MAKEFILE_LIST)))/../..)
BUILD_SCRIPT := $(ENGINE_ROOT)/build/mac-build-arm64-shims.sh
FRESHNESS_CHECK := $(ENGINE_ROOT)/build/release/check-shim-freshness.py

.PHONY: all ios tvos watchos xros check-freshness stamp

all: $(PLATFORMS)

ios:
	X86SIM_PLATFORM=ios bash "$(BUILD_SCRIPT)" simstubd

tvos:
	X86SIM_PLATFORM=tvos bash "$(BUILD_SCRIPT)" simstubd

watchos:
	X86SIM_PLATFORM=watchos bash "$(BUILD_SCRIPT)" simstubd

xros:
	X86SIM_PLATFORM=xros bash "$(BUILD_SCRIPT)" simstubd

check-freshness:
	python3 "$(FRESHNESS_CHECK)" --check --shims simstubd

stamp:
	python3 "$(FRESHNESS_CHECK)" --stamp --shims simstubd
