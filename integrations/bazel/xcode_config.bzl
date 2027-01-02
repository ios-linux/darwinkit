"""Synthetic Bazel @darwinkit_xcode_config repository rule for Linux & Windows hosts.

Reads installed Darwin SDK versions directly from $DARWIN_SDK_BUNDLE/Developer/Platforms/
<Platform>.platform/Developer/SDKs/<Platform>.sdk/SDKSettings.json so Bazel's rules_apple
and rules_swift resolve an `xcode_config` without requiring macOS `xcode-locator`.
"""

_DEFAULT_XCODE_VERSION = "27.2"
_DEFAULT_IOS_SDK = "27.2"
_DEFAULT_MACOS_SDK = "26.5"
_DEFAULT_TVOS_SDK = "27.2"
_DEFAULT_WATCHOS_SDK = "27.2"

def _read_sdk_version(repository_ctx, bundle_dir, platform_name, default_ver):
    if not bundle_dir:
        return default_ver
    sdk_settings = repository_ctx.path(
        "{}/Developer/Platforms/{}.platform/Developer/SDKs/{}.sdk/SDKSettings.json".format(
            bundle_dir,
            platform_name,
            platform_name,
        ),
    )
    if not sdk_settings.exists:
        return default_ver
    parsed = json.decode(repository_ctx.read(sdk_settings))
    ver = parsed.get("Version")
    return str(ver) if ver else default_ver

def _darwinkit_xcode_config_impl(repository_ctx):
    bundle_dir = repository_ctx.os.environ.get("DARWIN_SDK_BUNDLE", "")
    ios_ver = _read_sdk_version(repository_ctx, bundle_dir, "iPhoneSimulator", _DEFAULT_IOS_SDK)
    macos_ver = _read_sdk_version(repository_ctx, bundle_dir, "MacOSX", _DEFAULT_MACOS_SDK)
    tvos_ver = _read_sdk_version(repository_ctx, bundle_dir, "AppleTVSimulator", _DEFAULT_TVOS_SDK)
    watchos_ver = _read_sdk_version(repository_ctx, bundle_dir, "WatchSimulator", _DEFAULT_WATCHOS_SDK)
    xcode_ver = repository_ctx.os.environ.get("DARWINKIT_XCODE_VERSION", _DEFAULT_XCODE_VERSION)

    repository_ctx.file(
        "BUILD.bazel",
        content = """load("@apple_support//xcode:xcode_config.bzl", "xcode_config")
load("@apple_support//xcode:xcode_version.bzl", "xcode_version")

package(default_visibility = ["//visibility:public"])

xcode_version(
    name = "darwinkit_xcode",
    aliases = ["{xcode_ver}", "darwinkit"],
    default_ios_sdk_version = "{ios_ver}",
    default_macos_sdk_version = "{macos_ver}",
    default_tvos_sdk_version = "{tvos_ver}",
    default_watchos_sdk_version = "{watchos_ver}",
    version = "{xcode_ver}",
)

xcode_config(
    name = "host_xcodes",
    default = ":darwinkit_xcode",
    versions = [":darwinkit_xcode"],
)
""".format(
            xcode_ver = xcode_ver,
            ios_ver = ios_ver,
            macos_ver = macos_ver,
            tvos_ver = tvos_ver,
            watchos_ver = watchos_ver,
        ),
    )

darwinkit_xcode_config_repo = repository_rule(
    implementation = _darwinkit_xcode_config_impl,
    environ = [
        "DARWIN_SDK_BUNDLE",
        "DARWINKIT_XCODE_VERSION",
    ],
    local = True,
)

def _darwinkit_xcode_ext_impl(module_ctx):
    _ = module_ctx
    darwinkit_xcode_config_repo(name = "darwinkit_xcode_config")

darwinkit_xcode = module_extension(
    implementation = _darwinkit_xcode_ext_impl,
)
