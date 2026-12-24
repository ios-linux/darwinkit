# `x86sim` Headless CI CLI & Debugging Reference (`ubuntu-24.04`)

## 1. Core Lifecycle Commands
```bash
x86sim ctl xip applesim ./XcodeSystemResources.pkg --out "$X86SIM_APPLESIM"
x86sim runtime fetch 24B8117
x86sim device create --model "iPhone 17 Pro" --ios 24B8117 ci-dev   # --os is an alias of --ios
x86sim --phone ci-dev fidelity 1x      # 1x | fast (2x) | high; per-device, applied at the next boot
x86sim start ci-dev                     # x86sim start ci-dev --passkit if app uses PassKit/Apple Pay
x86sim --phone ci-dev wait home 600     # waits for SpringBoard home screen
x86sim --phone ci-dev install ./MyApp.app
touch launch.marker                     # crash reports older than this are not from this run
x86sim --phone ci-dev launch com.example.MyApp
x86sim --phone ci-dev ps                # running processes: is the app still up?
x86sim --phone ci-dev tap 200 320
x86sim --phone ci-dev screenshot ./screen.png
x86sim --phone ci-dev logs com.example.MyApp --lines 2000   # app os_log + last crash report, symbolicated
x86sim --phone ci-dev log stream --app com.example.MyApp    # live: relaunches the app with os_log recorded
x86sim stop ci-dev
```

## 2. Recommended Headless CI Environment Variables
| Variable | Value | Why |
|---|---|---|
| `X86SIM_NO_AUTO_AOT` / `X86SIM_APP_AOT` | `1` / `0` | Avoids slow install-time AOT compilation on ephemeral 4-vCPU runners |
| `A64_BOOTWATCH` | `1` | Enables automatic boot-stall diagnostic capture (`stall-*`) and one-shot restart recovery; pair with `A64_STALL_NOFRAME=240`, `A64_STALL_HOME=300`, `A64_STALL_IDLE=45` on CI |
| `A64_DROP` | `com.apple.PosterBoard` | Drops unused wallpaper renderer daemon on headless CI |
| `X86SIM_ENABLE_PASSKIT` | `1` *(optional)* | Re-enables `passd` / `financed` (paused by default for lower idle CPU) |
| `X86SIM_KEEP_DAEMONS` | comma list *(optional)* | Explicitly keeps named system daemons active (e.g. `passd,financed`) |
| `LP_NUM_THREADS` | unset *(1-dev)* / `1` *(multi-dev)* | Never set `LP_NUM_THREADS=4` on 4-vCPU runners (oversubscribes JIT threads) |

## 3. Debugging Common Failures
- **`Operation not permitted` on `x86sim start`:** Run `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`.
- **App launches then returns to SpringBoard:** Check `x86sim --phone ci-dev logs <bundle_id>` and `x86sim --phone ci-dev ps`, and collect this run's crash reports with [`scripts/collect-x86sim-crashes.sh`](../scripts/collect-x86sim-crashes.sh) `--since <marker touched before launch> --bundle-id <bundle_id> --out <dir>`. Don't copy every `.ips`/`.crash` under `$X86SIM_DATA`: the x86sim release ships two DemoApp fixture reports (`crash.ips`, `weird.ips`, bundle `dev.omarchy.demoapp`) there, and they would look like a crash on every run. Common causes: missing `UIApplicationSceneManifest` (required on iOS 27.2) or unsigned/missing entitlement section.
- **PassKit APIs fail in simulator:** Use `x86sim start <device> --passkit` (the device name comes first) or set `X86SIM_ENABLE_PASSKIT=1` (also auto-enabled when the app carries PassKit entitlements).
