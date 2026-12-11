# Capacity and cost observations

GitHub documents no usage charges for standard GitHub-hosted runners in public repositories. These runs used standard labels. Production costs depend on the private repository's runner category, included quota, actual usage and organization billing terms. [GitHub-hosted runner reference](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)

| Recorded image | Logical CPU count | RAM bytes |
| --- | ---: | ---: |
| Ubuntu x86-64 20261129.29.1 | 4 | 16,464,269,312 |
| Ubuntu ARM64 20261129.199.1 | 4 | 16,715,808,768 |
| macOS ARM64 20261130.0572.1 | 3 | 7,516,192,768 |

These values come from the runner inventory artifacts and describe the images observed in these runs. The [stage data](../../evidence/results/smoke-timings.csv) measures individual fixture operations. These intervals do not include all job setup, checkout, artifact transfer, retries or queueing, and the Ubuntu and macOS smoke workloads exercise different capabilities. Any migration estimate must use equivalent private and public workloads and record queue duration, job occupancy, retries, runner usage and storage separately.

[Runner inventory](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47240235768)

The [job occupancy sample](../../evidence/results/job-occupancy.csv) contains 15 GitHub job start and completion pairs, including the failed first Compose link. The recorded job windows sum to 3097 seconds (51.6 minutes) across the sampled jobs. This sum represents those job windows and excludes queueing, provisioning outside the reported timestamps and runs omitted from the sample.

## iOS 27.2 job windows on December 4, 2026

The [updated occupancy data](../../evidence/results/ios-27-2-job-occupancy.csv) includes 12 public jobs and two private staging jobs. Public job windows totaled 103m 46s for ten successes and 45m 32s for two failures. Rounding each window up gives 109 and 47 runner minutes. Run creation through reported job start took 3–5 seconds in this sample. GitHub’s timestamps do not isolate runner provisioning inside the job window.

| Observed job | Elapsed time | Rounded runner minutes |
| --- | ---: | ---: |
| xtool iOS simulator app build on Ubuntu | 2m 13s | 3 |
| xcross iPhone Compose app build on Ubuntu | 9m 22s | 10 |
| Ubuntu UIKit and native client workflow | 11m 08s | 12 |
| macOS ARM64 UIKit launch workflow | 5m 53s | 6 |
| Two Ubuntu guests with parallel native client sessions | 17m 29s | 18 |
| Failed combined Ubuntu job after xcross build and simulator restart | 30m 03s | 31 |
| Failed Ubuntu xcbuild job with an unlinked output bundle | 15m 29s | 16 |
| Private simulator components stage | 13s | 1 |
| Private simulator components and SDK stage | 38s | 1 |

Both UIKit jobs used iOS 27.2 on iPhone 17 Pro. Ubuntu fetched the runtime and verified a native client interaction. macOS used its preinstalled runtime and verified launch through the app marker. The hybrid Compose producer used 4m 53s on public macOS. The successful consumer used 12m 43s on public Ubuntu in a later run. [macOS UIKit](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47272544874) · [Ubuntu UIKit and client](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47273026017) · [Compose producer](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47272125747) · [Compose consumer](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47279122795)

Public standard compute has zero usage charge. GitHub lists private standard rates of $0.006 per minute for two-core Linux x86-64, $0.005 for two-core Linux ARM64 and $0.062 for standard macOS. Public standard Ubuntu provides four CPUs and 16 GB, compared with two CPUs and 8 GB for the private Ubuntu configurations. The selected private staging repository’s December 4 billing snapshot showed 38 macOS minutes, $2.356 gross compute and $0 net after the recorded discount. Its artifact storage also showed $0 net at the snapshot. GitHub accrues artifact storage hourly and accounts for caches separately. [Runner specifications](https://docs.github.com/en/actions/reference/runners/github-hosted-runners) · [Published rates](https://docs.github.com/en/billing/reference/actions-runner-pricing) · [Billing](https://docs.github.com/en/billing/concepts/product-billing/github-actions)

## Monthly scenarios

The 30-day scenarios repeat one observed single-guest Ubuntu workflow and one private staging minute per run. The macOS column uses the separate public UIKit reference. Private staging figures are gross before included usage and exclude storage and retries.

| Workflows per day | Workflows per month | Public Ubuntu minutes | Public macOS reference minutes | Private staging minutes | Private staging gross |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10 | 300 | 3,600 | 1,800 | 300 | $18.60 |
| 25 | 750 | 9,000 | 4,500 | 750 | $46.50 |
| 50 | 1,500 | 18,000 | 9,000 | 1,500 | $93.00 |
| 100 | 3,000 | 36,000 | 18,000 | 3,000 | $186.00 |

The observed 18-minute two-device job gives planning figures of 54 Ubuntu runner minutes for six devices across three jobs and 108 for twelve across six jobs. Both figures assume an independent repeat on every runner and exclude coordinated networking and admission overhead. A separate private stage per job gives $0.186 and $0.372 in gross staging compute under the published prices. GitHub lists a 20-job standard runner limit for Free, including at most five macOS jobs, $12 of included monthly compute for a Free organization, 500 MB of artifact storage and a 10 GB cache allowance per repository. The table gives measured distributed runs at six and twelve devices and a six-device networked room. Full-suite cost remains open. [Published limits](https://docs.github.com/en/actions/reference/limits) · [Two-device run](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47277861605)

## Distributed workload and matched app launches

The table separates end-to-end run time from the sum of GitHub job windows. The distributed workloads each used one software-composited iOS 27.2 guest per public standard Ubuntu runner, with a common start for native interaction. The matched warm-launch jobs each verified five new UIKit processes and five taps. Their job windows include platform-specific setup. The 30-minute idle run's job window includes setup and cleanup. [Four guests](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47357822785) · [Six guests](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47362417055) · [Eight guests](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47385941584) · [Ubuntu launches](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47362381537) · [Apple launches](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47360345642) · [Ubuntu soak](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47357382475)

| Public standard runner workload | Run creation through last completion | Sum of job windows | Rounded runner minutes |
| --- | ---: | ---: | ---: |
| Four synchronized Ubuntu guests | 20m 53s | 83m 12s | 84 |
| Six synchronized Ubuntu guests | 21m 06s | 125m 56s | 128 |
| Eight synchronized Ubuntu guests | 24m 12s | 192m 48s | 200 |
| Twelve synchronized Ubuntu guests, first attempt (nine passed) | 20m 15s | 240m 30s | 249 |
| Twelve synchronized Ubuntu guests, verified retry | 22m 25s | 266m 23s | 276 |
| Four Ubuntu guests on one runner | 32m 35s | 32m 31s | 33 |
| Five Ubuntu guests on one runner, preinstalled app | 35m 14s | 35m 11s | 36 |
| Six Ubuntu guests on one runner, preinstalled app | 29m 37s | 29m 33s | 30 |
| Six-device UIKit TCP room across two standard Ubuntu runners | 27m 07s | 53m 45s | 55 |
| Interrupted Ubuntu runtime fetch, verified recovery and native app | 12m 27s | 12m 22s | 13 |
| Five warm launches on Ubuntu | 12m 10s | 12m 06s | 13 |
| Five warm launches on macOS ARM64 | 10m 06s | 10m 00s | 10 |
| Single Ubuntu 30-minute idle workload | 41m 39s | 41m 35s | 42 |
| Matched original Compose on Ubuntu | 30m 00s | 29m 56s | 30 |
| Matched original Compose on macOS ARM64 | 16m 09s | 16m 06s | 17 |
| Matched hybrid XCUITest on Ubuntu | 15m 09s | 15m 06s | 16 |
| Matched native XCUITest on macOS ARM64 | 15m 15s | 15m 11s | 16 |

The six same-runner guests produced six isolated UIKit checks and screenshots in one job. The native assertions matched the distributed fixture, with a different setup and saturation profile. [Six-guest timings and resource measurements](../../evidence/results/ubuntu-x86sim-six-guest-preinstalled-native-interaction.json)

The six-device room consumed two 26m 44s runner windows and a 17-second hosted verification job. The interrupted-runtime check occupied one Ubuntu runner. A separate hosted Apple job prepared each workload's private simulator inputs outside these measured windows. [Room job and verifier](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47455132333) · [Recovery measurements](../../evidence/results/ubuntu-ios-27-2-runtime-download-recovery.json)

The private input for the six-runner test took 1m 52s from dispatch to reported start, then 13s to finish. Its rounded staging occupancy was one minute. The first follow-up xcross staging request expired after 15m 03s with no assigned runner or steps in the job record. Queueing and job occupancy can differ substantially, and the expired record contains no measured runner execution or charge. These runs do not estimate any paid runner performance. [Hosted runner specifications and wait times](https://docs.github.com/en/actions/reference/runners/github-hosted-runners) · [Published pricing and job rounding](https://docs.github.com/en/billing/reference/actions-runner-pricing)

For the matched native UIKit workload, the five successful Ubuntu jobs consumed 75 rounded runner minutes and the five successful macOS ARM64 jobs consumed 39. Two additional macOS setup failures consumed 23 rounded minutes. The figures are derived from the recorded GitHub job start and completion times. They exclude the prior encrypted input preparation and artifact storage charges. All of these qualification jobs used public standard compute. [Hosted analysis](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47395258045/artifacts/15873740126) · [Timing and scope](../performance/ios-27-2-runtime.md#hosted-native-uikit-pipeline)

The two successful matched Compose jobs per platform used 56 rounded minutes on standard Ubuntu and 33 on macOS ARM64. The Ubuntu jobs include runtime download, private component receipt and the xcross build. The earlier Apple components producer is outside these job windows. A separate hybrid Compose run used seven rounded minutes on standard macOS for the original build and 25 rounded minutes across its two Ubuntu consumers. [Hosted repeated comparison](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47444400770/artifacts/15899531384) · [Hybrid job measurements](../../evidence/results/ios-27-2-hybrid-compose-two-ubuntu-runners.json)

The matched XCUITest pair used 32 rounded runner minutes. The preceding Apple job that compiled and packaged the Ubuntu test product and simulator support took 137 seconds of occupancy, or three rounded minutes. The Ubuntu job also includes runtime preparation and native UIKit preflight. [Hosted comparison](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47431679894/artifacts/15890719180) · [Private handoff preparation job](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47427119651)

The two-session UIKit comparison used 22 rounded Ubuntu minutes and 19 Apple minutes. Both jobs verified both native interactions and 30 observations. The separate prepared official x86Sim Action occupied 994 seconds, or 17 rounded Ubuntu minutes, including local base setup and the native app check. [Matched two-session measurements](../../evidence/results/ios-27-2-matched-two-native-sessions.json) · [Official Action timing](../../evidence/results/x86sim-official-action-prepared-native-pool-pass.json)

The same-source Apple Compose repeat used 16 rounded minutes. The failed Ubuntu dependency attempt used eight rounded minutes and yielded no native timing. These Ubuntu job figures exclude the earlier encrypted Apple input preparation. [Apple repeat](../../evidence/results/macos-27-2-compose-same-source-repeat.json) · [Ubuntu rate-limit attempt](../../evidence/results/ubuntu-matched-compose-repeat-maven-rate-limit.json)
