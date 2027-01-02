//! x86sim ctl chaos: deterministic fault-injection stress runner (core chaos.rs, Wave S).
use anyhow::Result;
use clap::Parser;
use x86sim_core::chaos::{self, ChaosConfig, DryRunExecutor, LiveSimExecutor};

#[derive(Parser)]
struct Args {
    /// target app bundle id (required for app kill/relaunch and crash checks)
    #[arg(long, default_value = "")]
    app: String,
    /// deterministic RNG seed
    #[arg(long, default_value_t = 0xda7a_105)]
    seed: u64,
    /// number of chaos fault steps to execute
    #[arg(long, default_value_t = 20)]
    steps: usize,
    /// minimum delay between faults in milliseconds
    #[arg(long, default_value_t = 250)]
    min_interval_ms: u64,
    /// maximum delay between faults in milliseconds
    #[arg(long, default_value_t = 1500)]
    max_interval_ms: u64,
    /// plan and execute without touching a live simulator
    #[arg(long)]
    dry_run: bool,
    /// skip restoring default orientation / Dynamic Type / net mocks on completion
    #[arg(long)]
    no_restore: bool,
    /// keep injecting faults even if the app crashes mid-run
    #[arg(long)]
    continue_on_crash: bool,
    /// print report as JSON
    #[arg(long)]
    json: bool,
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim ctl chaos", a);
    let cfg = ChaosConfig {
        seed: a.seed,
        steps: a.steps,
        bundle_id: a.app,
        min_interval_ms: a.min_interval_ms,
        max_interval_ms: a.max_interval_ms,
        restore_after: !a.no_restore,
        stop_on_crash: !a.continue_on_crash,
        ..Default::default()
    };
    let report = if a.dry_run {
        let mut dry = DryRunExecutor::default();
        chaos::run_chaos(&cfg, &mut dry)?
    } else {
        let inst = x86sim_core::instance::load(&x86sim_core::devlife::configured_device());
        let mut live = LiveSimExecutor::new(inst);
        chaos::run_chaos(&cfg, &mut live)?
    };
    if a.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "chaos seed={} steps={}/{} crashes={} restored={} passed={}",
            report.seed,
            report.executed_steps,
            report.planned_steps,
            report.crashes_detected,
            report.restored,
            report.passed
        );
    }
    Ok(if report.passed { 0 } else { 1 })
}
