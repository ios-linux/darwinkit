//! Order-dependent XCTest flake bisector (`FEAT-S-DX` / Wave S).
//!
//! Given an ordered test sequence `prefix` followed by a failing `victim` test that passes in
//! isolation, finds the minimal polluting subset:
//! - Fast `O(log N)` binary search locates any single polluter in at most `2 * ceil(log2 N)`
//!   probes (plus 2 initial checks: isolation + full reproduction).
//! - Automatic `ddmin` (Zeller Delta Debugging) fallback locates minimal multi-polluter
//!   combinations when two or more earlier tests must interact to break `victim`.

use super::args::{strip_args, Args};
use super::model::Summary;
use super::report::Console;
use super::shard::selector;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Result of running a single probe `[...subset, victim]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeOutcome {
    /// `victim` passed after running the probe prefix.
    Pass,
    /// `victim` failed after running the probe prefix.
    Fail,
    /// The probe could not produce a valid verdict (device crash/hang/infra error).
    InfraError,
}

/// Terminal classification of a flake-bisection run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BisectStatus {
    /// Located a single polluting test in `O(log N)` probes.
    FoundSinglePolluter,
    /// Located a 1-minimal multi-test polluting combination via `ddmin`.
    FoundMultiPolluter,
    /// `victim` already fails when run completely alone (not order-dependent).
    FailsInIsolation,
    /// `victim` passed even after the full `prefix` (non-reproducible / timing flake).
    DidNotReproduce,
    /// No preceding tests existed before `victim` and `victim` passed in isolation.
    EmptyPrefix,
    /// Aborted because a probe hit an infrastructure error.
    InfraFailure,
}

/// One recorded probe in the bisection trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BisectStep {
    pub step: usize,
    pub prefix_len: usize,
    pub outcome: ProbeOutcome,
    pub note: String,
}

/// Complete machine-readable bisection report (`bisect.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BisectReport {
    pub victim: String,
    pub status: BisectStatus,
    pub polluters: Vec<String>,
    pub probes: usize,
    pub original_prefix_len: usize,
    pub history: Vec<BisectStep>,
}

/// Bisects `prefix` to find the minimal ordered subset of tests that causes `victim` to fail.
///
/// `run_probe(subset, victim)` executes `subset` followed by `victim` in order and reports
/// whether `victim` passed, failed, or suffered an infrastructure failure.
pub fn bisect_order_dependent<F>(
    prefix: &[String],
    victim: &str,
    mut run_probe: F,
) -> BisectReport
where
    F: FnMut(&[String], &str) -> ProbeOutcome,
{
    let clean_prefix: Vec<String> = prefix
        .iter()
        .filter(|t| t.as_str() != victim)
        .cloned()
        .collect();
    let original_prefix_len = clean_prefix.len();
    let mut history = Vec::new();
    let mut probes = 0usize;

    let mut probe = |subset: &[String], note: String| -> ProbeOutcome {
        probes += 1;
        let outcome = run_probe(subset, victim);
        history.push(BisectStep {
            step: probes,
            prefix_len: subset.len(),
            outcome,
            note,
        });
        outcome
    };

    // Step 1: Isolation check — if victim fails alone, it is not an order-dependent flake.
    match probe(&[], "isolation check (victim alone)".into()) {
        ProbeOutcome::Fail => {
            return BisectReport {
                victim: victim.to_string(),
                status: BisectStatus::FailsInIsolation,
                polluters: vec![],
                probes,
                original_prefix_len,
                history,
            };
        }
        ProbeOutcome::InfraError => {
            return BisectReport {
                victim: victim.to_string(),
                status: BisectStatus::InfraFailure,
                polluters: vec![],
                probes,
                original_prefix_len,
                history,
            };
        }
        ProbeOutcome::Pass => {}
    }

    if clean_prefix.is_empty() {
        return BisectReport {
            victim: victim.to_string(),
            status: BisectStatus::EmptyPrefix,
            polluters: vec![],
            probes,
            original_prefix_len,
            history,
        };
    }

    // Step 2: Full-prefix reproduction check.
    match probe(&clean_prefix, format!("full prefix check ({} tests)", clean_prefix.len())) {
        ProbeOutcome::Pass => {
            return BisectReport {
                victim: victim.to_string(),
                status: BisectStatus::DidNotReproduce,
                polluters: vec![],
                probes,
                original_prefix_len,
                history,
            };
        }
        ProbeOutcome::InfraError => {
            return BisectReport {
                victim: victim.to_string(),
                status: BisectStatus::InfraFailure,
                polluters: vec![],
                probes,
                original_prefix_len,
                history,
            };
        }
        ProbeOutcome::Fail => {}
    }

    // Step 3: Fast O(log N) binary search for a single polluter.
    let mut cand = clean_prefix;
    let mut needs_ddmin = false;
    while cand.len() > 1 {
        let mid = cand.len() / 2;
        let left = &cand[..mid];
        let right = &cand[mid..];
        match probe(left, format!("binary search left half [0..{mid})")) {
            ProbeOutcome::Fail => {
                cand = left.to_vec();
                continue;
            }
            ProbeOutcome::InfraError => {
                return BisectReport {
                    victim: victim.to_string(),
                    status: BisectStatus::InfraFailure,
                    polluters: vec![],
                    probes,
                    original_prefix_len,
                    history,
                };
            }
            ProbeOutcome::Pass => {}
        }
        match probe(right, format!("binary search right half [{mid}..{})", cand.len())) {
            ProbeOutcome::Fail => {
                cand = right.to_vec();
            }
            ProbeOutcome::InfraError => {
                return BisectReport {
                    victim: victim.to_string(),
                    status: BisectStatus::InfraFailure,
                    polluters: vec![],
                    probes,
                    original_prefix_len,
                    history,
                };
            }
            ProbeOutcome::Pass => {
                // Neither half alone reproduces -> interaction spans both halves.
                needs_ddmin = true;
                break;
            }
        }
    }

    if !needs_ddmin {
        return BisectReport {
            victim: victim.to_string(),
            status: BisectStatus::FoundSinglePolluter,
            polluters: cand,
            probes,
            original_prefix_len,
            history,
        };
    }

    // Step 4: Zeller ddmin fallback for minimal multi-polluter interactions (preserving order).
    let mut n = 2usize.min(cand.len());
    loop {
        if cand.len() <= 1 {
            break;
        }
        let chunks = partition_ranges(cand.len(), n);
        let mut reduced = false;

        // First try reducing to any single chunk.
        for (idx, (start, end)) in chunks.iter().copied().enumerate() {
            let sub = &cand[start..end];
            if sub.is_empty() || sub.len() == cand.len() {
                continue;
            }
            match probe(sub, format!("ddmin chunk {}/{n} [{start}..{end})", idx + 1)) {
                ProbeOutcome::Fail => {
                    cand = sub.to_vec();
                    n = 2usize.min(cand.len());
                    reduced = true;
                    break;
                }
                ProbeOutcome::InfraError => {
                    return BisectReport {
                        victim: victim.to_string(),
                        status: BisectStatus::InfraFailure,
                        polluters: vec![],
                        probes,
                        original_prefix_len,
                        history,
                    };
                }
                ProbeOutcome::Pass => {}
            }
        }
        if reduced {
            continue;
        }

        // Next try complements (cand \ chunk).
        for (idx, (start, end)) in chunks.iter().copied().enumerate() {
            let mut comp = Vec::with_capacity(cand.len() - (end - start));
            comp.extend_from_slice(&cand[..start]);
            comp.extend_from_slice(&cand[end..]);
            if comp.is_empty() || comp.len() == cand.len() {
                continue;
            }
            match probe(&comp, format!("ddmin complement {}/{n} drop [{start}..{end})", idx + 1)) {
                ProbeOutcome::Fail => {
                    cand = comp;
                    n = n.saturating_sub(1).max(2).min(cand.len());
                    reduced = true;
                    break;
                }
                ProbeOutcome::InfraError => {
                    return BisectReport {
                        victim: victim.to_string(),
                        status: BisectStatus::InfraFailure,
                        polluters: vec![],
                        probes,
                        original_prefix_len,
                        history,
                    };
                }
                ProbeOutcome::Pass => {}
            }
        }
        if reduced {
            continue;
        }

        if n >= cand.len() {
            break;
        }
        n = (n * 2).min(cand.len());
    }

    let status = if cand.len() == 1 {
        BisectStatus::FoundSinglePolluter
    } else {
        BisectStatus::FoundMultiPolluter
    };
    BisectReport {
        victim: victim.to_string(),
        status,
        polluters: cand,
        probes,
        original_prefix_len,
        history,
    }
}

fn partition_ranges(len: usize, n: usize) -> Vec<(usize, usize)> {
    let parts = n.max(1).min(len);
    let base = len / parts;
    let rem = len % parts;
    let mut out = Vec::with_capacity(parts);
    let mut cur = 0;
    for i in 0..parts {
        let size = base + usize::from(i < rem);
        out.push((cur, cur + size));
        cur += size;
    }
    out
}

/// Evaluates whether `victim` passed or failed in a probe `Summary`.
pub fn summary_outcome(sum: &Summary, victim: &str) -> ProbeOutcome {
    let norm = |s: &str| s.trim_end_matches("()").to_string();
    let v_norm = norm(victim);
    for t in &sum.targets {
        for test in &t.tests {
            let full = format!("{}/{}", t.name, test.identifier);
            let short = format!("{}/{}", test.short_class(), test.name);
            if norm(&full) == v_norm || norm(&test.identifier) == v_norm || norm(&short) == v_norm {
                return match test.result.as_str() {
                    "passed" | "expected_failure" => ProbeOutcome::Pass,
                    "failed" => ProbeOutcome::Fail,
                    _ => ProbeOutcome::InfraError,
                };
            }
        }
    }
    ProbeOutcome::InfraError
}

/// Live CLI entry point for `x86sim test --bisect-flake <VICTIM_TEST_ID>`.
pub fn main(a: &Args, dev: &Path, con: &Console) -> Result<i32> {
    let victim = a
        .bisect_flake
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| crate::exit::fail(2, "x86sim test: --bisect-flake requires a test identifier"))?
        .to_string();

    let out = std::path::absolute(
        a.out
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| super::scratch(&format!("bisect-{}", super::strftime(super::now(), "%Y%m%d-%H%M%S", false)))),
    )?;
    std::fs::create_dir_all(&out)?;

    let mut base = strip_args(
        &a.argv,
        &["--bisect-flake", "--out", "--json", "--junit", "--result-bundle", "--result-stream", "--only-testing"],
        &["--class-reset", "--enumerate-tests", "--quiet", "--verbose"],
    );
    base.retain(|x| !x.starts_with("-only-testing:"));

    // Discover candidate ordering via Mach-O symbols if requested, otherwise via device enumeration.
    let ordered: Vec<String> = if a.discover_macho {
        super::targets::discover_args_tests(a)?
    } else {
        let enum_out = out.join("bisect-enumeration.json");
        let mut cmd = crate::aot::tool("ctl");
        cmd.arg("test")
            .args(&base)
            .args(["--enumerate-tests", "--enumeration-format", "json", "--enumeration-style", "flat", "--enumeration-output"])
            .arg(&enum_out)
            .arg("--out")
            .arg(out.join("enumerate"))
            .env("X86SIM_DEVICE", dev);
        let _ = crate::devlife::output_within(&mut cmd, std::time::Duration::from_secs(600));
        let v: serde_json::Value = std::fs::read(&enum_out)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| crate::exit::fail(2, "x86sim test: --bisect-flake could not enumerate tests"))?;
        v["values"][0]["enabledTests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x["identifier"].as_str().map(String::from))
            .collect()
    };

    let norm = |s: &str| s.trim_end_matches("()").to_string();
    let v_norm = norm(&victim);
    let prefix: Vec<String> = match ordered.iter().position(|id| norm(id) == v_norm || id.ends_with(&v_norm)) {
        Some(pos) => ordered[..pos].to_vec(),
        None => ordered,
    };

    let mut probe_idx = 0usize;
    let report = bisect_order_dependent(&prefix, &victim, |subset, vic| {
        probe_idx += 1;
        let probe_dir = out.join(format!("probe-{probe_idx:03}"));
        let _ = std::fs::create_dir_all(&probe_dir);
        let js = probe_dir.join("summary.json");
        let mut args = base.clone();
        args.push("--quiet".into());
        for t in subset {
            args.extend(["--only-testing".into(), selector(t)]);
        }
        args.extend(["--only-testing".into(), selector(vic)]);
        args.extend(["--out".into(), probe_dir.display().to_string(), "--json".into(), js.display().to_string()]);
        let mut cmd = crate::aot::tool("ctl");
        cmd.arg("test").args(&args).env("X86SIM_DEVICE", dev);
        let _ = crate::devlife::output_within(&mut cmd, std::time::Duration::from_secs_f64(a.timeout.max(60.0)));
        match std::fs::read(&js).ok().and_then(|b| serde_json::from_slice::<Summary>(&b).ok()) {
            Some(s) => summary_outcome(&s, vic),
            None => ProbeOutcome::InfraError,
        }
    });

    let report_path = out.join("bisect.json");
    std::fs::write(&report_path, serde_json::to_string_pretty(&report)? + "\n")?;

    match a.json.as_deref() {
        Some("-") => println!("{}", serde_json::to_string_pretty(&report)?),
        Some(j) => std::fs::write(j, serde_json::to_string_pretty(&report)? + "\n")?,
        None if !a.quiet => {
            con.out(&format!(
                "bisect {:?} for {} in {} probes (prefix {}): polluters={:?}",
                report.status, report.victim, report.probes, report.original_prefix_len, report.polluters
            ));
            con.out(&format!("bisect report: {}", report_path.display()));
        }
        None => {}
    }

    Ok(match report.status {
        BisectStatus::FoundSinglePolluter | BisectStatus::FoundMultiPolluter => 0,
        BisectStatus::FailsInIsolation | BisectStatus::DidNotReproduce | BisectStatus::EmptyPrefix => 1,
        BisectStatus::InfraFailure => 2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_tests(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("MyTests/Suite{}/test_{i:04}", i / 10)).collect()
    }

    #[test]
    fn single_polluter_64_tests_is_o_log_n() {
        let prefix = mk_tests(64);
        let culprit = prefix[41].clone();
        let victim = "MyTests/VictimSuite/testVictim";
        let report = bisect_order_dependent(&prefix, victim, |sub, _| {
            if sub.iter().any(|t| t == &culprit) {
                ProbeOutcome::Fail
            } else {
                ProbeOutcome::Pass
            }
        });
        assert_eq!(report.status, BisectStatus::FoundSinglePolluter);
        assert_eq!(report.polluters, vec![culprit]);
        assert!(
            report.probes <= 2 + 2 * 6,
            "expected O(log N) <= 14 probes for N=64, got {}",
            report.probes
        );
    }

    #[test]
    fn single_polluter_1000_tests_is_o_log_n() {
        let prefix = mk_tests(1000);
        let culprit = prefix[731].clone();
        let victim = "MyTests/VictimSuite/testVictim";
        let report = bisect_order_dependent(&prefix, victim, |sub, _| {
            if sub.iter().any(|t| t == &culprit) {
                ProbeOutcome::Fail
            } else {
                ProbeOutcome::Pass
            }
        });
        assert_eq!(report.status, BisectStatus::FoundSinglePolluter);
        assert_eq!(report.polluters, vec![culprit]);
        assert!(
            report.probes <= 2 + 2 * 10,
            "expected O(log N) <= 22 probes for N=1000, got {}",
            report.probes
        );
    }

    #[test]
    fn multi_polluter_two_tests_found_via_ddmin() {
        let prefix = mk_tests(32);
        let p1 = prefix[5].clone();
        let p2 = prefix[26].clone();
        let victim = "MyTests/VictimSuite/testVictim";
        let report = bisect_order_dependent(&prefix, victim, |sub, _| {
            let has1 = sub.iter().any(|t| t == &p1);
            let has2 = sub.iter().any(|t| t == &p2);
            if has1 && has2 {
                ProbeOutcome::Fail
            } else {
                ProbeOutcome::Pass
            }
        });
        assert_eq!(report.status, BisectStatus::FoundMultiPolluter);
        assert_eq!(report.polluters, vec![p1, p2]);
    }

    #[test]
    fn multi_polluter_order_sensitive_pair_preserves_order() {
        let prefix = mk_tests(20);
        let p1 = prefix[3].clone();
        let p2 = prefix[17].clone();
        let victim = "MyTests/VictimSuite/testVictim";
        let report = bisect_order_dependent(&prefix, victim, |sub, _| {
            let i1 = sub.iter().position(|t| t == &p1);
            let i2 = sub.iter().position(|t| t == &p2);
            if let (Some(a), Some(b)) = (i1, i2) {
                if a < b {
                    return ProbeOutcome::Fail;
                }
            }
            ProbeOutcome::Pass
        });
        assert_eq!(report.status, BisectStatus::FoundMultiPolluter);
        assert_eq!(report.polluters, vec![p1, p2]);
    }

    #[test]
    fn fails_in_isolation_stops_in_one_probe() {
        let prefix = mk_tests(16);
        let report = bisect_order_dependent(&prefix, "MyTests/V/testBroken", |_, _| ProbeOutcome::Fail);
        assert_eq!(report.status, BisectStatus::FailsInIsolation);
        assert_eq!(report.probes, 1);
        assert!(report.polluters.is_empty());
    }

    #[test]
    fn did_not_reproduce_stops_in_two_probes() {
        let prefix = mk_tests(16);
        let report = bisect_order_dependent(&prefix, "MyTests/V/testHeisenbug", |_, _| ProbeOutcome::Pass);
        assert_eq!(report.status, BisectStatus::DidNotReproduce);
        assert_eq!(report.probes, 2);
        assert!(report.polluters.is_empty());
    }

    #[test]
    fn empty_prefix_and_victim_stripped_from_prefix() {
        let victim = "MyTests/V/testSelf";
        let report = bisect_order_dependent(&[victim.to_string()], victim, |_, _| ProbeOutcome::Pass);
        assert_eq!(report.status, BisectStatus::EmptyPrefix);
        assert_eq!(report.original_prefix_len, 0);
        assert_eq!(report.probes, 1);
    }

    #[test]
    fn infra_error_aborts_cleanly() {
        let prefix = mk_tests(16);
        let mut calls = 0usize;
        let report = bisect_order_dependent(&prefix, "MyTests/V/testCrash", |_, _| {
            calls += 1;
            match calls {
                1 => ProbeOutcome::Pass,
                2 => ProbeOutcome::Fail,
                _ => ProbeOutcome::InfraError,
            }
        });
        assert_eq!(report.status, BisectStatus::InfraFailure);
        assert_eq!(report.probes, 3);
    }
}
