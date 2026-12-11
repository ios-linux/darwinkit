# Benchmark distributions, raw observations and long-run attempts

Cells read n / min / p50 / nearest-rank p95 / max. p95 is the maximum for series of fewer than 20 samples. A one-sample min/max is a measurement and does not estimate a population percentile. No interpolation across workloads.

| Actual dataset and endpoint | Units | Ubuntu x86-64 | macOS ARM64 | Raw records |
| --- | --- | --- | --- | --- |
| Original UIKit full pipeline, dispatch to job start | seconds | 5 / 3.000 / 3.000 / 4.000 / 4.000 | 5 / 3.000 / 4.000 / 5.000 / 5.000 | [stage records](../evidence/results/ios-27-2-native-uikit-pipeline.json) |
| Original UIKit full pipeline, dispatch to job end | seconds | 5 / 779.000 / 811.000 / 1183.000 / 1183.000 | 5 / 371.000 / 388.000 / 544.000 / 544.000 | [stage records](../evidence/results/ios-27-2-native-uikit-pipeline.json) |
| Original UIKit full pipeline, assigned job occupancy | seconds | 5 / 776.000 / 807.000 / 1180.000 / 1180.000 | 5 / 367.000 / 385.000 / 539.000 / 539.000 | [stage records](../evidence/results/ios-27-2-native-uikit-pipeline.json) |
| Original Compose repeated pipeline, dispatch to job start | seconds | 2 / 4.000 / 4.000 / 4.000 / 4.000 | 2 / 3.000 / 3.500 / 4.000 / 4.000 | [stage records](../evidence/results/ios-27-2-repeat-matched-compose-pipeline.json) |
| Original Compose repeated pipeline, dispatch to job end | seconds | 2 / 1564.000 / 1682.000 / 1800.000 / 1800.000 | 2 / 953.000 / 961.000 / 969.000 / 969.000 | [stage records](../evidence/results/ios-27-2-repeat-matched-compose-pipeline.json) |
| Original Compose repeated pipeline, assigned job occupancy | seconds | 2 / 1560.000 / 1678.000 / 1796.000 / 1796.000 | 2 / 949.000 / 957.500 / 966.000 / 966.000 | [stage records](../evidence/results/ios-27-2-repeat-matched-compose-pipeline.json) |
| Warm capture, server capture | ms | 15 / 88.300 / 108.500 / 153.500 / 153.500 | 15 / 999.600 / 1475.600 / 2252.100 / 2252.100 | [Ubuntu](../evidence/results/ubuntu-native-screenshot-capture-and-transfer.json) · [macOS](../evidence/results/macos-native-screenshot-capture-and-transfer.json) |
| Warm capture, request round trip | ms | 15 / 89.189 / 109.664 / 154.526 / 154.526 | 15 / 1002.156 / 1480.822 / 2259.769 / 2259.769 | [Ubuntu](../evidence/results/ubuntu-native-screenshot-capture-and-transfer.json) · [macOS](../evidence/results/macos-native-screenshot-capture-and-transfer.json) |
| Warm capture, PNG retrieval | ms | 15 / 0.377 / 0.498 / 0.705 / 0.705 | 15 / 0.544 / 1.601 / 9.570 / 9.570 | [Ubuntu](../evidence/results/ubuntu-native-screenshot-capture-and-transfer.json) · [macOS](../evidence/results/macos-native-screenshot-capture-and-transfer.json) |
| Five warm app launches, response | seconds | 5 / 1.165 / 1.367 / 1.414 / 1.414 | 5 / 11.595 / 11.789 / 12.586 / 12.586 | [Ubuntu](../evidence/results/ubuntu-five-warm-app-launches.json) · [macOS](../evidence/results/macos-five-warm-app-launches.json) |
| Five warm app launches, native ready | seconds | 5 / 4.515 / 5.081 / 5.557 / 5.557 | 5 / 11.760 / 12.036 / 12.817 / 12.817 | [Ubuntu](../evidence/results/ubuntu-five-warm-app-launches.json) · [macOS](../evidence/results/macos-five-warm-app-launches.json) |
| Five warm app launches, verified interaction | seconds | 5 / 5.652 / 6.332 / 6.780 / 6.780 | 5 / 13.351 / 13.597 / 15.133 / 15.133 | [Ubuntu](../evidence/results/ubuntu-five-warm-app-launches.json) · [macOS](../evidence/results/macos-five-warm-app-launches.json) |

| Native UIKit fresh observation | seconds | 75 / 0.099 / 0.238 / 4.865 / 5.628 | 75 / 0.043 / 0.088 / 0.175 / 0.484 | [75-per-host native series](../evidence/results/ios-27-2-repeated-native-runtime-timing.json) |
| Home or bootstatus wait | seconds | 5 / 216.210 / 228.230 / 412.390 / 412.390 | 5 / 107.000 / 113.000 / 217.000 / 217.000 | [75-per-host native series](../evidence/results/ios-27-2-repeated-native-runtime-timing.json) |
| Native UIKit action through observation | seconds | 5 / 1.384 / 2.203 / 4.896 / 4.896 | 5 / 0.700 / 0.811 / 1.400 / 1.400 | [75-per-host native series](../evidence/results/ios-27-2-repeated-native-runtime-timing.json) |
| Full screenshot request, completed UIKit sessions | seconds | 5 / 0.183 / 0.270 / 0.536 / 0.536 | 5 / 1.084 / 1.234 / 1.329 / 1.329 | [75-per-host native series](../evidence/results/ios-27-2-repeated-native-runtime-timing.json) |

### Failure denominators

- Same-workload native UIKit pipeline cohorts recorded 5/5 successful Ubuntu jobs and 5/7 successful macOS jobs. Both Apple failures were setup failures. The pooled latency measurements described in the main report use the completed sessions.
- The matched published Compose cohort comprises exactly 2/2 successful jobs on each host. Separate build/input/harness failures are visible in the census and trace. A failed xcross repeat returned Maven Central HTTP 429 and another completed install/launch before authenticated toggle failed. These carry distinct acceptance scopes and do not form an unbiased repeat cohort.
- The matched XCUITest pair is 1/1 per host for the intentional positive and negative controls. The expected app/test failure is a successful test verdict. A separate Apple repeat and standalone Ubuntu source run measure distinct pipeline conditions.

### Documented 30-minute soak series

Named cohort includes **13 distinct attempted workflows** with cancellation and documented partial coverage. Workflow conclusions are 10 failure, 3 success. This explicitly identified subset is not a reliability estimate for all requests or an exhaustive tag over arbitrary dispatch inputs.

| Run | Named workload | Workflow verdict | Scope verdict | Evidence |
| --- | --- | --- | --- | --- |
| [47348928643](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47348928643) | x86sim-bundled-mesa-thirty-minute-soak-failure | failure | failed | [result](../evidence/results/x86sim-bundled-mesa-thirty-minute-soak-failure.json) |
| [47352020719](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47352020719) | x86sim-default-mesa-second-soak-failure | failure | failed | [result](../evidence/results/x86sim-default-mesa-second-soak-failure.json) |
| [47357382475](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47357382475) | x86sim-software-compositing-thirty-minute-soak | success | verified | [result](../evidence/results/x86sim-software-compositing-thirty-minute-soak.json) |
| [47370997475](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47370997475) | Apple runner allocation ended before the workload | failure | incomplete | [checkpoint](../QUALIFICATION_CHECKPOINT.md) |
| [47375423523](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47375423523) | macos-axe-serve-thirty-minute-soak-first-sample-timeout | failure | failed | [result](../evidence/results/macos-axe-serve-thirty-minute-soak-first-sample-timeout.json) |
| [47379717296](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47379717296) | macos-oneshot-axe-soak-third-observation-timeout | failure | failed | [result](../evidence/results/macos-oneshot-axe-soak-third-observation-timeout.json) |
| [47385143637](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47385143637) | macos-oneshot-axe-soak-partial-series | failure | partial | [result](../evidence/results/macos-oneshot-axe-soak-partial-series.json) |
| [47388980755](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47388980755) | Apple 55/60 verification, five driver timeouts | failure | incomplete | [checkpoint](../QUALIFICATION_CHECKPOINT.md) |
| [47400298310](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47400298310) | macos-instrumented-soak-startup-timeout | failure | failed | [result](../evidence/results/macos-instrumented-soak-startup-timeout.json) |
| [47402377573](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47402377573) | macos-27-2-instrumented-30-minute-soak-four-timeouts | failure | failed | [result](../evidence/results/macos-27-2-instrumented-30-minute-soak-four-timeouts.json) |
| [47411808654](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47411808654) | macos-27-2-native-soak-warm-admission-timeout | failure | failed | [result](../evidence/results/macos-27-2-native-soak-warm-admission-timeout.json) |
| [47418377218](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47418377218) | macos-27-2-stabilized-30-minute-soak | success | verified | [result](../evidence/results/macos-27-2-stabilized-30-minute-soak.json) |
| [47462675733](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47462675733) | ubuntu-27-2-three-guest-native-soak | success | verified | [result](../evidence/results/ubuntu-27-2-three-guest-native-soak.json) |

### Resource and graphics evidence

- [Measured memory and capacity chart](performance/consolidated-resource-usage.html) · [Resource fetch samples](../evidence/results/ubuntu-video-first-runtime-fetch-resources.csv) · [Component package extraction samples](../evidence/results/ubuntu-video-first-package-extraction-resources.csv) · [six-device observations](../evidence/results/ubuntu-x86sim-six-guest-preinstalled-native-interaction.json) · [matched six-device TCP room](../evidence/results/ubuntu-ios-27-2-six-device-overlay-room.json).
- [Native graphics timings](performance/ios-27-2-native-graphics.html) graph elapsed compute/draw cases. FPS, per-frame timing percentiles, CPU/GPU utilization traces for continuous usage, and long-duration matched UI videos are **NOT MEASURED**. The preparation memory series is host available memory during one fetch; it is not app utilization or memory per guest.
- [UIKit verified recording](../evidence/screenshots/ui-test-actions-ios-counter-recording.gif) contains two distinct encoded frames. [Screen capture samples and hash proof](../evidence/results/ui-test-actions-ubuntu-native-recording.json).
- [All Actions job windows](../evidence/results/consolidated-actions-jobs.csv) and [all public runs](../evidence/results/consolidated-actions-runs.csv), including cancelled and failed.
