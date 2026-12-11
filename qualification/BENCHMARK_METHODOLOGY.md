# Benchmark methodology

Compare an identical fixture revision, target architecture where supported, runtime build, build type, assertion set and workload. Report current production and matched runtime references separately. Use fresh runners for independent cold samples and record cache provenance for warm samples.

Record each attempt with source, tools, image, runner architecture, cache state, setup and transfer timings, resource samples, outcome and failure class. Measure queue time separately from execution and report end-to-end wall time and aggregate runner time. Include download, extraction, compilation, link, package, boot, install, launch, test, capture and cleanup where applicable. Retain failed attempts, timeouts and retries.

Report sample counts, success rates, median and dispersion. Report tails only with enough observations to interpret them. Publish raw observations and exact inclusion rules. Treat single-run diagnostic timing as a smoke result. Compare cost only where workload scope and correctness match.

Advance multi-device samples from a verified single device through progressive fanout. Record per-device success, elapsed time, host consumption and isolation checks. Run longer soak experiments after the shorter workloads succeed.

The [first fanout sample](reports/performance/simulator-fanout.md) records one and two devices under the same pinned source and recorded runtime pairing. Treat it as a smoke comparison while repeatability and host headroom remain unmeasured.
