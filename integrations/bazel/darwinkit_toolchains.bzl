"""DarwinKit Bzlmod toolchain extension for Linux and Windows exec platforms.

Generates a repository (`@darwinkit_apple_toolchains`) containing real `darwinkit_apple_toolchain`
and `toolchain(...)` targets wired to `platform_common.ToolchainInfo` for `@platforms//os:linux`
and `@platforms//os:windows` (`x86_64`/`arm64`) exec platforms targeting Apple iOS and macOS.
"""

_EXEC_PLATFORMS = [
    ("linux_x86_64", "@platforms//os:linux", "@platforms//cpu:x86_64"),
    ("linux_arm64", "@platforms//os:linux", "@platforms//cpu:arm64"),
    ("windows_x86_64", "@platforms//os:windows", "@platforms//cpu:x86_64"),
    ("windows_arm64", "@platforms//os:windows", "@platforms//cpu:arm64"),
]

_TARGET_PLATFORMS = [
    ("ios_arm64", "@platforms//os:ios", "@platforms//cpu:arm64", "iphonesimulator"),
    ("ios_x86_64", "@platforms//os:ios", "@platforms//cpu:x86_64", "iphonesimulator"),
    ("macos_arm64", "@platforms//os:macos", "@platforms//cpu:arm64", "macosx"),
    ("macos_x86_64", "@platforms//os:macos", "@platforms//cpu:x86_64", "macosx"),
]

def _render_toolchain_info_bzl(bundle, metalc, cache_url):
    return """DARWINKIT_SDK_BUNDLE = {bundle}
DARWINKIT_METALC = {metalc}
DARWINKIT_CACHE_URL = {cache_url}

DarwinKitAppleToolchainInfo = provider(
    doc = "Resolved DarwinKit cross-compilation toolchain paths for Linux/Windows hosts.",
    fields = [
        "exec_os",
        "exec_cpu",
        "target_os",
        "target_cpu",
        "sdk_name",
        "sdk_bundle",
        "metalc",
        "cache_url",
    ],
)

def _darwinkit_apple_toolchain_impl(ctx):
    info = DarwinKitAppleToolchainInfo(
        exec_os = ctx.attr.exec_os,
        exec_cpu = ctx.attr.exec_cpu,
        target_os = ctx.attr.target_os,
        target_cpu = ctx.attr.target_cpu,
        sdk_name = ctx.attr.sdk_name,
        sdk_bundle = ctx.attr.sdk_bundle,
        metalc = ctx.attr.metalc,
        cache_url = ctx.attr.cache_url,
    )
    return [
        platform_common.ToolchainInfo(darwinkit = info),
        info,
    ]

darwinkit_apple_toolchain = rule(
    implementation = _darwinkit_apple_toolchain_impl,
    attrs = {{
        "exec_os": attr.string(mandatory = True),
        "exec_cpu": attr.string(mandatory = True),
        "target_os": attr.string(mandatory = True),
        "target_cpu": attr.string(mandatory = True),
        "sdk_name": attr.string(mandatory = True),
        "sdk_bundle": attr.string(default = DARWINKIT_SDK_BUNDLE),
        "metalc": attr.string(default = DARWINKIT_METALC),
        "cache_url": attr.string(default = DARWINKIT_CACHE_URL),
    }},
)
""".format(
        bundle = repr(bundle),
        metalc = repr(metalc),
        cache_url = repr(cache_url),
    )

def _render_toolchains_build_bazel():
    chunks = [
        """load(":toolchain_info.bzl", "darwinkit_apple_toolchain")

package(default_visibility = ["//visibility:public"])

toolchain_type(name = "apple_cross_toolchain_type")

config_setting(
    name = "exec_linux",
    constraint_values = ["@platforms//os:linux"],
)

config_setting(
    name = "exec_windows",
    constraint_values = ["@platforms//os:windows"],
)

filegroup(
    name = "darwinkit_toolchain_metadata",
    srcs = ["toolchain_info.bzl"],
)
""",
    ]
    for exec_name, exec_os, exec_cpu in _EXEC_PLATFORMS:
        for target_name, target_os, target_cpu, sdk_name in _TARGET_PLATFORMS:
            tc_name = "{exec_name}_to_{target_name}".format(
                exec_name = exec_name,
                target_name = target_name,
            )
            chunks.append(
                """
darwinkit_apple_toolchain(
    name = "{tc_name}_impl",
    exec_os = "{exec_os}",
    exec_cpu = "{exec_cpu}",
    target_os = "{target_os}",
    target_cpu = "{target_cpu}",
    sdk_name = "{sdk_name}",
)

toolchain(
    name = "{tc_name}",
    exec_compatible_with = [
        "{exec_os}",
        "{exec_cpu}",
    ],
    target_compatible_with = [
        "{target_os}",
        "{target_cpu}",
    ],
    toolchain = ":{tc_name}_impl",
    toolchain_type = ":apple_cross_toolchain_type",
)
""".format(
                    tc_name = tc_name,
                    exec_os = exec_os,
                    exec_cpu = exec_cpu,
                    target_os = target_os,
                    target_cpu = target_cpu,
                    sdk_name = sdk_name,
                ),
            )
    return "".join(chunks)

def _darwinkit_toolchains_repo_impl(repository_ctx):
    bundle = repository_ctx.os.environ.get("DARWIN_SDK_BUNDLE", "")
    metalc = repository_ctx.os.environ.get("DARWINKIT_METALC", "darwinkit-metalc")
    cache_url = repository_ctx.os.environ.get("DARWINKIT_CACHE_URL", "http://127.0.0.1:9090")

    repository_ctx.file(
        "toolchain_info.bzl",
        content = _render_toolchain_info_bzl(bundle, metalc, cache_url),
    )

    repository_ctx.file(
        "BUILD.bazel",
        content = _render_toolchains_build_bazel(),
    )

darwinkit_toolchains_repo = repository_rule(
    implementation = _darwinkit_toolchains_repo_impl,
    environ = [
        "DARWIN_SDK_BUNDLE",
        "DARWINKIT_METALC",
        "DARWINKIT_CACHE_URL",
    ],
    local = True,
)

def _darwinkit_toolchains_ext_impl(module_ctx):
    _ = module_ctx
    darwinkit_toolchains_repo(name = "darwinkit_apple_toolchains")

darwinkit_toolchains = module_extension(
    implementation = _darwinkit_toolchains_ext_impl,
)
