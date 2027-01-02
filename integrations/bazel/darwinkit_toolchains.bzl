"""DarwinKit Bzlmod toolchain extension for Linux and Windows exec platforms.

Generates a repository (`@darwinkit_apple_toolchains`) describing DarwinKit's native Apple
cross-build tools (`xcrun`, `clang`, `swiftc`, `ld64.lld`, `darwinkit-metalc`, `actool`,
`ibtool`) for `@platforms//os:linux` and `@platforms//os:windows` exec platforms targeting
Apple iOS Simulator, iOS, and macOS.
"""

def _darwinkit_toolchains_repo_impl(repository_ctx):
    bundle = repository_ctx.os.environ.get("DARWIN_SDK_BUNDLE", "")
    metalc = repository_ctx.os.environ.get("DARWINKIT_METALC", "darwinkit-metalc")
    cache_url = repository_ctx.os.environ.get("DARWINKIT_CACHE_URL", "http://127.0.0.1:9090")

    repository_ctx.file(
        "toolchain_info.bzl",
        content = """DARWINKIT_SDK_BUNDLE = {bundle}
DARWINKIT_METALC = {metalc}
DARWINKIT_CACHE_URL = {cache_url}
""".format(
            bundle = repr(bundle),
            metalc = repr(metalc),
            cache_url = repr(cache_url),
        ),
    )

    repository_ctx.file(
        "BUILD.bazel",
        content = """package(default_visibility = ["//visibility:public"])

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
