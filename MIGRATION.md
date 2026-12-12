# Migrating to `ios-linux/darwinkit`

darwinkit is the unified successor of `ios-linux/ios-on-linux` (actions, reusable workflows, skills), `ios-linux/x86sim`
(the simulator engine, now `engine/`), `ios-linux/xtool` (now `engine/xtool`, shipped inside the same AppImage) and the
Kotlin integration of `ios-linux/ios-linux-qualification` (now `integrations/kotlin-linux-apple/`). The directory layout
of `actions/`, `.github/workflows/`, `scripts/`, `skills/` and `integrations/kotlin-linux-apple/` is unchanged.

## The one-line switch

Replace the repository name in every `uses:` line:

```diff
-      - uses: ios-linux/ios-on-linux/actions/setup-toolchain@main
+      - uses: ios-linux/darwinkit/actions/setup-toolchain@v1.0.0
```

The same swap works for `actions/setup-apple-sdk`, `actions/package-macos`, `actions/notarize-macos` and the reusable
workflows (`.github/workflows/build-ios-linux.yml`, `build-macos-linux.yml`, `run-ios-x86sim.yml`). For a one-shot
rewrite of a consumer repository:

```bash
grep -rl 'ios-linux/ios-on-linux/' .github | xargs sed -i 's#ios-linux/ios-on-linux/#ios-linux/darwinkit/#g'
```

## What changes underneath

| | ios-on-linux | darwinkit |
|---|---|---|
| Release | `xtool-280c93a8c` + `v0.11.0-wave-l.3` (two AppImages) | `v1.0.0`: one AppImage, `darwinkit-1.0.0-x86_64.AppImage` |
| SHA-256 | two pins | `6fc6c09bea136e83e173c6b023022d83d59daad218a48d52130853ddb22e6131` |
| `install_xtool: 'true'` | downloads `xtool-x86_64.AppImage`, puts its `usr/lib` on `LD_LIBRARY_PATH`, wraps `git`/`curl` | an `xtool` shim that runs `AppRun xtool` from the darwinkit AppImage; `LD_LIBRARY_PATH` untouched |
| `install_x86sim: 'true'` | downloads the x86sim AppImage | the same darwinkit AppImage (extracted once for both) |
| Bug reports | `ios-linux/ios-on-linux/issues` | `ios-linux/darwinkit/issues` |

Inputs that keep working unchanged: `install_xtool`, `install_x86sim`, `install_rcodesign`, `install_packaging_tools`,
`pkg_tools_release_url`, `pkg_tools_sha256`. Outputs `bin_dir` and `x86sim_appimage_dir` and the environment variables
`XTOOL_BIN`, `X86SIM_BIN`, `X86SIM_APPIMAGE_DIR` keep their meaning (`X86SIM_APPIMAGE_DIR` is the darwinkit AppImage
root, laid out as before). New: `DARWINKIT_APPIMAGE_DIR`.

Deprecated inputs `xtool_release_url`, `xtool_sha256`, `x86sim_release_url`, `x86sim_appimage_name`, `x86sim_sha256`
are accepted and ignored with a warning; pin with `darwinkit_release_url`, `darwinkit_appimage_name` and
`darwinkit_sha256` instead.

The legacy repositories are left exactly as they are: existing consumers keep working until they switch.

## Workarounds you can drop

- **`x86sim device delete` exiting 3 on runners** ([ios-on-linux#16](https://github.com/ios-linux/ios-on-linux/issues/16)):
  delete now removes the overlay work folder itself: as the user in no-root mode, or with `sudo -n` where sudo needs
  no password. A step that runs `sudo -n rm -rf --one-file-system -- "$X86SIM_CACHE/a64prefix-<name>.workdir"` after
  the delete is no longer needed, and `device delete --stop` exits 0.
- **iOS lanes limited to single-device Bonjour rows** ([ios-on-linux#17](https://github.com/ios-linux/ios-on-linux/issues/17)):
  set `X86SIM_MDNS_WIRE=1` (or the service types, e.g. `X86SIM_MDNS_WIRE=_parlor._tcp`) in the environment of
  `x86sim start`. The phone's Bonjour then reaches the runner's network (multicast DNS, IPv4), and LAN peers such as an
  Android device's NSD on the same network can discover it and be discovered by it.
