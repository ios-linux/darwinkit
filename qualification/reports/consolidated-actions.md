# Public GitHub Actions census

Snapshot from Actions REST, through the latest included dispatch `2026-12-05T04:36:59Z` and completion update `2026-12-05T05:07:33Z`. The census begins at `2026-12-04T00:58:56Z` and includes all public workflow objects returned by pagination at the census.

- **985** runs. **693 success**, **278 failure**, **14 cancelled**, **0 queued or in progress** at census. **0** GitHub run IDs had a native rerun attempt. A new dispatch after a failed experiment is another run ID; no single global manual-retry taxonomy exists.
- **2093** job records. **1130** assigned job windows had both timestamps. Jobs that never received a runner, skipped matrix jobs, and queue time contribute no charged minutes here. Architecture follows recorded job labels; Xcode and macOS labels are grouped together below and are not an independent hardware inventory for every legacy job.
- Run creation through terminal update averaged **476.52 s**. Sample count / min / median / nearest-rank p95 / max: **985 / 0.00 / 94.00 / 1777.00 / 3316.00 s**. This heterogeneous corpus includes validation, staging, setup negatives and research workflows.
- Dispatch to first assigned job: **965 / 2.00 / 3.00 / 14.00 / 787.00 s** (count/min/p50/p95/max). Subsequent job start delays include dependency, queue and synchronization wait; image provisioning alone is **NOT MEASURED**.
- **772 live artifacts**, **966,932,023 compressed bytes** at enumeration. This measures current listed public artifacts. Deleted bytes, expired data, lifetime GB-hours, traffic and private package storage are **NOT MEASURED**. The cache-usage API returned **0 active entries and 0 bytes**.

| Runner group | Assigned windows | Occupancy minutes, unrounded | Per-job rounded minutes | Dispatch→job start n/min/p50/p95/max (s) |
| --- | ---: | ---: | ---: | --- |
| Ubuntu x86-64 | 888 | 7555.90 | 8,177 | 888 / 2.00 / 3.00 / 5.00 / 1610.00 |
| Ubuntu ARM64 | 18 | 8.83 | 22 | 18 / 5.00 / 6.00 / 33.00 / 33.00 |
| macOS | 224 | 1631.10 | 1,744 | 224 / 2.00 / 5.00 / 365.00 / 787.00 |

The Linux subtotal is the sum of both Ubuntu categories. The macOS figure includes the standard Mac handoff jobs dispatched in this public repository. Do not add the old standalone private billing sample to the public corpus. These are occupancy estimates from job timestamps, not an invoice.

## Handoff census increment

The 06:58 UTC Actions API snapshot adds 68 dispatches after the prior 04:36:59 UTC cutoff. It contains 48 successes, 13 failures, three cancellations and four active runs. Its 65 completed assigned job windows occupied 289.20 Ubuntu x86-64 minutes and 138.57 macOS ARM64 minutes. The median dispatch to the first completed assigned job start was 3 seconds, with a p95 of 4 seconds across 61 runs. Active job occupancy will appear after completion. [Incremental run and job dataset](../evidence/results/qualification-actions-handoff-increment.json)

Across both snapshots, the public repository had 1,053 dispatches, including 741 successes, 291 failures and 17 cancellations at the cut. There were zero native reruns. New manual dispatches after a failure have separate run IDs. The summed completed occupancy was 7,845.10 minutes on Ubuntu x86-64, 8.83 on Ubuntu ARM64 and 1,769.67 on macOS. The later storage inventory listed 813 live artifacts and 1,577,575,531 compressed bytes. The cache API still showed zero active entries and zero bytes. Download traffic and lifetime storage remain **NOT MEASURED**.

## All workflow definitions in the census

| Workflow | Success | Failure | Cancelled | Other | Total |
| --- | ---: | ---: | ---: | ---: | ---: |
| .github/workflows/linux-x86sim-runtime.yml | 0 | 3 | 0 | 0 | 3 |
| .github/workflows/macos-kmp-tests.yml | 0 | 1 | 0 | 0 | 1 |
| .github/workflows/macos-xcode-27-reference.yml | 0 | 2 | 0 | 0 | 2 |
| .github/workflows/upstream-packages.yml | 0 | 1 | 0 | 0 | 1 |
| Compare observed native UIKit accessibility | 1 | 0 | 0 | 0 | 1 |
| Encrypted private Xcode component handoff | 134 | 1 | 0 | 0 | 135 |
| Evidence validation | 301 | 27 | 0 | 0 | 328 |
| Kotlin Native test reference on macOS ARM64 | 4 | 0 | 0 | 0 | 4 |
| Linux SDK-free object feasibility | 2 | 0 | 1 | 0 | 3 |
| Measure qualified native iOS pipelines | 5 | 0 | 0 | 0 | 5 |
| Measure the qualified native UIKit pipeline | 2 | 0 | 0 | 0 | 2 |
| Official x86Sim Action with a native iOS fixture | 4 | 8 | 0 | 0 | 12 |
| Public Ubuntu build with hosted Xcode SDK inputs | 14 | 15 | 1 | 0 | 30 |
| Runner inventory | 3 | 0 | 1 | 0 | 4 |
| Signed Swift bootstrap on Ubuntu | 1 | 1 | 0 | 0 | 2 |
| Stock Kotlin Native Apple-target KLIB | 1 | 0 | 0 | 0 | 1 |
| Swift package test reference on macOS ARM64 | 2 | 3 | 0 | 0 | 5 |
| Symbolicate an original iOS simulator crash on Ubuntu | 0 | 1 | 0 | 0 | 1 |
| Synthetic private container registry handoff | 1 | 0 | 0 | 0 | 1 |
| Ubuntu Compose rendering and input control | 0 | 1 | 1 | 0 | 2 |
| Ubuntu SDK-free final Mach-O link | 1 | 1 | 0 | 0 | 2 |
| Upstream package integrity | 9 | 1 | 0 | 0 | 10 |
| Verify distributed iOS fanout evidence | 1 | 0 | 0 | 0 | 1 |
| Xcode 27.2 input acquisition probe | 1 | 0 | 0 | 0 | 1 |
| macOS Kotlin and Compose reference | 17 | 18 | 1 | 0 | 36 |
| macOS Xcode 27.2 and iOS 27.2 matched reference | 27 | 38 | 0 | 0 | 65 |
| macOS iOS 27.2 Interface Builder reference | 1 | 2 | 0 | 0 | 3 |
| macOS iOS 27.2 Metal compute | 1 | 0 | 0 | 0 | 1 |
| macOS iOS 27.2 Xcode resources reference | 2 | 0 | 0 | 0 | 2 |
| macOS iOS 27.2 native graphics | 1 | 0 | 0 | 0 | 1 |
| macOS native accessibility reference | 5 | 3 | 0 | 0 | 8 |
| macOS simulator reference | 5 | 0 | 3 | 0 | 8 |
| macOS two-simulator isolation | 4 | 6 | 0 | 0 | 10 |
| ui-test-actions iOS entry point on Ubuntu | 22 | 3 | 0 | 0 | 25 |
| ui-test-actions macOS loopback reference | 2 | 0 | 0 | 0 | 2 |
| x86Sim ARM64 JIT execution on Ubuntu | 0 | 2 | 0 | 0 | 2 |
| x86Sim Linux development shim compilation | 1 | 1 | 0 | 0 | 2 |
| x86Sim iOS runtime on standard Ubuntu | 118 | 139 | 6 | 0 | 263 |

[All run IDs, conclusions, timestamps and attempt counts](../evidence/results/consolidated-actions-runs.csv) · [All job rows and rounded windows](../evidence/results/consolidated-actions-jobs.csv). Read a raw run via `https://github.com/ios-linux/ios-linux-qualification/actions/runs/<run_id>`. Read scoped failures, reasons and counterexamples in the [complete requirement trace](consolidated-requirements.md).
