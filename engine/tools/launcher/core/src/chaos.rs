//! Deterministic simulator fault-injection runner (`x86sim chaos`, `FEAT-S-DX` / Wave S).
//!
//! Injects reproducible sequences of real-world mobile chaos faults using a deterministic seeded
//! PRNG (`SplitMix64`) so any discovered crash, hang, or layout regression can be replayed
//! bit-for-bit with `--seed <N>`:
//! - Network packet loss / offline / reset / timeout (`net::add_mock` fail rules)
//! - Network latency injection (`net::add_mock` `latency_ms`)
//! - Low-memory pressure bursts (`sim_memory_warning` / `didReceiveMemoryWarning`)
//! - App kill & relaunch resilience (`apps::terminate` + `apps::launch`)
//! - Device orientation rotation stress (`portrait`, `landscapeLeft`, `landscapeRight`, `portraitUpsideDown`)
//! - Dynamic Type content-size stress (`extra-small` .. `accessibility-extra-extra-extra-large`)

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Standard iOS orientations exercised by chaos rotation stress.
pub const ORIENTATIONS: &[&str] = &[
    "portrait",
    "landscapeLeft",
    "landscapeRight",
    "portraitUpsideDown",
];

/// Standard iOS Dynamic Type content sizes exercised by chaos accessibility stress.
pub const CONTENT_SIZES: &[&str] = &[
    "extra-small",
    "medium",
    "large",
    "extra-extra-large",
    "accessibility-medium",
    "accessibility-extra-extra-extra-large",
];

/// Network failure modes supported by `net::add_mock`.
pub const NET_FAIL_MODES: &[&str] = &["offline", "timeout", "reset", "dns"];

/// Deterministic 64-bit SplitMix64 PRNG (identical sequence across all platforms and architectures).
#[derive(Clone, Debug)]
pub struct SeededRng {
    state: u64,
}

impl SeededRng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn range_u64(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
        let Some(diff) = hi_inclusive.checked_sub(lo) else {
            return lo;
        };
        match diff.checked_add(1) {
            Some(span) => lo + (self.next_u64() % span),
            None => self.next_u64(),
        }
    }

    pub fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % items.len();
        &items[idx]
    }
}

/// One concrete chaos fault injected into the target device/app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FaultKind {
    NetworkLoss {
        fail_mode: String,
        duration_ms: u64,
    },
    NetworkLatency {
        latency_ms: u64,
        duration_ms: u64,
    },
    MemoryPressure {
        bursts: u8,
    },
    AppKillRelaunch {
        bundle_id: String,
        relaunch_delay_ms: u64,
    },
    OrientationRotate {
        orientation: String,
    },
    DynamicTypeChange {
        content_size: String,
    },
}

/// Relative probability weights for each fault category (0 disables that fault category).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChaosWeights {
    pub network_loss: u32,
    pub network_latency: u32,
    pub memory_pressure: u32,
    pub app_kill_relaunch: u32,
    pub orientation_rotate: u32,
    pub dynamic_type: u32,
}

impl Default for ChaosWeights {
    fn default() -> Self {
        Self {
            network_loss: 20,
            network_latency: 20,
            memory_pressure: 20,
            app_kill_relaunch: 10,
            orientation_rotate: 15,
            dynamic_type: 15,
        }
    }
}

impl ChaosWeights {
    pub fn total(&self) -> u32 {
        self.network_loss
            .saturating_add(self.network_latency)
            .saturating_add(self.memory_pressure)
            .saturating_add(self.app_kill_relaunch)
            .saturating_add(self.orientation_rotate)
            .saturating_add(self.dynamic_type)
    }
}

/// Configuration for a deterministic chaos stress run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChaosConfig {
    pub seed: u64,
    pub steps: usize,
    pub bundle_id: String,
    pub min_interval_ms: u64,
    pub max_interval_ms: u64,
    pub weights: ChaosWeights,
    /// Restore orientation (`portrait`), Dynamic Type (`large`), and clear net mocks after run.
    pub restore_after: bool,
    /// Stop immediately on first detected app crash/unresponsive death.
    pub stop_on_crash: bool,
}

impl Default for ChaosConfig {
    fn default() -> Self {
        Self {
            seed: 0xda7a_105_u64,
            steps: 20,
            bundle_id: String::new(),
            min_interval_ms: 250,
            max_interval_ms: 1500,
            weights: ChaosWeights::default(),
            restore_after: true,
            stop_on_crash: true,
        }
    }
}

/// One scheduled fault step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChaosStep {
    pub index: usize,
    pub delay_ms: u64,
    pub fault: FaultKind,
}

/// Deterministic fault schedule generated from a [`ChaosConfig`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChaosSchedule {
    pub seed: u64,
    pub bundle_id: String,
    pub steps: Vec<ChaosStep>,
}

impl ChaosSchedule {
    /// Generates a 100% deterministic fault timeline for `cfg.seed`.
    pub fn generate(cfg: &ChaosConfig) -> Result<Self> {
        ensure!(cfg.steps > 0 && cfg.steps <= 10_000, "chaos steps must be 1..=10000");
        let total_w = cfg.weights.total();
        ensure!(total_w > 0, "at least one chaos fault weight must be > 0");
        let mut rng = SeededRng::new(cfg.seed);
        let mut steps = Vec::with_capacity(cfg.steps);
        for i in 0..cfg.steps {
            let delay_ms = rng.range_u64(cfg.min_interval_ms, cfg.max_interval_ms);
            let mut pick = (rng.next_u64() % u64::from(total_w)) as u32;
            let fault = if pick < cfg.weights.network_loss {
                FaultKind::NetworkLoss {
                    fail_mode: (*rng.choose(NET_FAIL_MODES)).to_string(),
                    duration_ms: rng.range_u64(300, 3000),
                }
            } else {
                pick -= cfg.weights.network_loss;
                if pick < cfg.weights.network_latency {
                    FaultKind::NetworkLatency {
                        latency_ms: rng.range_u64(150, 2500),
                        duration_ms: rng.range_u64(500, 4000),
                    }
                } else {
                    pick -= cfg.weights.network_latency;
                    if pick < cfg.weights.memory_pressure {
                        FaultKind::MemoryPressure {
                            bursts: rng.range_u64(1, 3) as u8,
                        }
                    } else {
                        pick -= cfg.weights.memory_pressure;
                        if pick < cfg.weights.app_kill_relaunch {
                            FaultKind::AppKillRelaunch {
                                bundle_id: cfg.bundle_id.clone(),
                                relaunch_delay_ms: rng.range_u64(200, 1500),
                            }
                        } else {
                            pick -= cfg.weights.app_kill_relaunch;
                            if pick < cfg.weights.orientation_rotate {
                                FaultKind::OrientationRotate {
                                    orientation: (*rng.choose(ORIENTATIONS)).to_string(),
                                }
                            } else {
                                FaultKind::DynamicTypeChange {
                                    content_size: (*rng.choose(CONTENT_SIZES)).to_string(),
                                }
                            }
                        }
                    }
                }
            };
            steps.push(ChaosStep {
                index: i + 1,
                delay_ms,
                fault,
            });
        }
        Ok(Self {
            seed: cfg.seed,
            bundle_id: cfg.bundle_id.clone(),
            steps,
        })
    }
}

/// Execution result of one chaos step.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StepOutcome {
    pub index: usize,
    pub fault: FaultKind,
    pub ok: bool,
    pub app_alive_after: bool,
    pub detail: String,
    pub elapsed_ms: u64,
}

/// Complete JSON report produced by a chaos run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChaosReport {
    pub schema: u32,
    pub seed: u64,
    pub bundle_id: String,
    pub planned_steps: usize,
    pub executed_steps: usize,
    pub crashes_detected: usize,
    pub restored: bool,
    pub passed: bool,
    pub total_ms: u64,
    pub outcomes: Vec<StepOutcome>,
}

/// Platform executor trait driving fault injection against a live simulator or dry-run harness.
pub trait ChaosExecutor {
    fn sleep(&mut self, dur: Duration);
    fn apply_fault(&mut self, fault: &FaultKind) -> Result<String>;
    fn check_app_alive(&mut self, bundle_id: &str) -> Result<bool>;
    fn restore(&mut self, bundle_id: &str) -> Result<()>;
}

/// Dry-run executor recording the deterministic schedule without mutating a simulator.
#[derive(Default)]
pub struct DryRunExecutor {
    pub applied: Vec<FaultKind>,
    pub restored_called: bool,
}

impl ChaosExecutor for DryRunExecutor {
    fn sleep(&mut self, _dur: Duration) {}

    fn apply_fault(&mut self, fault: &FaultKind) -> Result<String> {
        self.applied.push(fault.clone());
        Ok("dry-run".into())
    }

    fn check_app_alive(&mut self, _bundle_id: &str) -> Result<bool> {
        Ok(true)
    }

    fn restore(&mut self, _bundle_id: &str) -> Result<()> {
        self.restored_called = true;
        Ok(())
    }
}

/// Live Unix simulator executor driving real network mocks, memory warnings, kills, rotations,
/// and Dynamic Type updates on a running simulator [`crate::instance::Instance`].
#[cfg(unix)]
pub struct LiveSimExecutor {
    inst: crate::instance::Instance,
    active_mock_ids: Vec<String>,
}

#[cfg(unix)]
impl LiveSimExecutor {
    pub fn new(inst: crate::instance::Instance) -> Self {
        Self {
            inst,
            active_mock_ids: Vec::new(),
        }
    }

    fn clear_active_mocks(&mut self) {
        for id in self.active_mock_ids.drain(..) {
            let _ = crate::net::remove_mock(&self.inst, Some(&id));
        }
    }
}

#[cfg(unix)]
impl ChaosExecutor for LiveSimExecutor {
    fn sleep(&mut self, dur: Duration) {
        std::thread::sleep(dur);
    }

    fn apply_fault(&mut self, fault: &FaultKind) -> Result<String> {
        match fault {
            FaultKind::NetworkLoss {
                fail_mode,
                duration_ms,
            } => {
                let rule = crate::net::add_mock(
                    &self.inst,
                    &serde_json::json!({"url": "*", "fail": fail_mode}),
                )?;
                let id = rule["id"].as_str().unwrap_or("").to_string();
                if !id.is_empty() {
                    self.active_mock_ids.push(id.clone());
                }
                std::thread::sleep(Duration::from_millis(*duration_ms));
                if !id.is_empty() {
                    let _ = crate::net::remove_mock(&self.inst, Some(&id));
                    self.active_mock_ids.retain(|x| x != &id);
                }
                Ok(format!("network {fail_mode} for {duration_ms} ms"))
            }
            FaultKind::NetworkLatency {
                latency_ms,
                duration_ms,
            } => {
                let rule = crate::net::add_mock(
                    &self.inst,
                    &serde_json::json!({"url": "*", "latency_ms": latency_ms}),
                )?;
                let id = rule["id"].as_str().unwrap_or("").to_string();
                if !id.is_empty() {
                    self.active_mock_ids.push(id.clone());
                }
                std::thread::sleep(Duration::from_millis(*duration_ms));
                if !id.is_empty() {
                    let _ = crate::net::remove_mock(&self.inst, Some(&id));
                    self.active_mock_ids.retain(|x| x != &id);
                }
                Ok(format!("network +{latency_ms} ms latency for {duration_ms} ms"))
            }
            FaultKind::MemoryPressure { bursts } => {
                for i in 0..(*bursts).max(1) {
                    self.inst.memory_warning()?;
                    if i + 1 < *bursts {
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
                Ok(format!("sent {bursts} memory warning burst(s)"))
            }
            FaultKind::AppKillRelaunch {
                bundle_id,
                relaunch_delay_ms,
            } => {
                ensure!(!bundle_id.is_empty(), "bundle_id required for app kill/relaunch");
                let _ = crate::apps::terminate(&self.inst, bundle_id);
                std::thread::sleep(Duration::from_millis(*relaunch_delay_ms));
                crate::apps::launch(&self.inst, bundle_id, &[])?;
                Ok(format!("restarted {bundle_id} after {relaunch_delay_ms} ms"))
            }
            FaultKind::OrientationRotate { orientation } => {
                crate::hid::Hid::new(&self.inst.sock).orientation(orientation);
                Ok(format!("orientation -> {orientation}"))
            }
            FaultKind::DynamicTypeChange { content_size } => {
                let args = vec!["content_size".to_string(), content_size.clone()];
                crate::devctl::run_captured(&self.inst.dir, "ui", &args, &|| false)
                    .map_err(|e| anyhow::anyhow!("content_size {content_size}: {e}"))?;
                Ok(format!("content_size -> {content_size}"))
            }
        }
    }

    fn check_app_alive(&mut self, bundle_id: &str) -> Result<bool> {
        if bundle_id.is_empty() {
            return Ok(true);
        }
        let dev = crate::simctl::Dev::of(&self.inst);
        Ok(crate::simctl::pidof(&dev, bundle_id, 1.0)?.is_some())
    }

    fn restore(&mut self, _bundle_id: &str) -> Result<()> {
        self.clear_active_mocks();
        crate::hid::Hid::new(&self.inst.sock).orientation("portrait");
        let args = vec!["content_size".to_string(), "large".to_string()];
        let _ = crate::devctl::run_captured(&self.inst.dir, "ui", &args, &|| false);
        Ok(())
    }
}

/// Executes a [`ChaosConfig`] against any [`ChaosExecutor`] with guaranteed cleanup/restore.
pub fn run_chaos(cfg: &ChaosConfig, exec: &mut dyn ChaosExecutor) -> Result<ChaosReport> {
    let schedule = ChaosSchedule::generate(cfg)?;
    let t0 = Instant::now();
    let mut outcomes = Vec::with_capacity(schedule.steps.len());
    let mut crashes = 0usize;

    for step in &schedule.steps {
        exec.sleep(Duration::from_millis(step.delay_ms));
        let st = Instant::now();
        let (ok, detail) = match exec.apply_fault(&step.fault) {
            Ok(msg) => (true, msg),
            Err(e) => (false, format!("{e:#}")),
        };
        let alive = exec.check_app_alive(&cfg.bundle_id).unwrap_or(false);
        if !alive {
            crashes += 1;
        }
        outcomes.push(StepOutcome {
            index: step.index,
            fault: step.fault.clone(),
            ok,
            app_alive_after: alive,
            detail,
            elapsed_ms: st.elapsed().as_millis() as u64,
        });
        if (!alive || !ok) && cfg.stop_on_crash {
            break;
        }
    }

    let restored = if cfg.restore_after {
        exec.restore(&cfg.bundle_id).is_ok()
    } else {
        false
    };

    let executed_steps = outcomes.len();
    let passed = crashes == 0 && outcomes.iter().all(|o| o.ok);
    Ok(ChaosReport {
        schema: 1,
        seed: cfg.seed,
        bundle_id: cfg.bundle_id.clone(),
        planned_steps: schedule.steps.len(),
        executed_steps,
        crashes_detected: crashes,
        restored,
        passed,
        total_ms: t0.elapsed().as_millis() as u64,
        outcomes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_seed_reproduces_identical_schedule_and_diverges_on_other_seeds() {
        let cfg1 = ChaosConfig {
            seed: 42,
            steps: 25,
            bundle_id: "com.example.App".into(),
            ..Default::default()
        };
        let s1a = ChaosSchedule::generate(&cfg1).unwrap();
        let s1b = ChaosSchedule::generate(&cfg1).unwrap();
        assert_eq!(s1a, s1b);

        let cfg2 = ChaosConfig { seed: 43, ..cfg1 };
        let s2 = ChaosSchedule::generate(&cfg2).unwrap();
        assert_ne!(s1a.steps, s2.steps);

        // Full u64 range and inverted/degenerate bounds must never overflow.
        let mut rng = SeededRng::new(7);
        let _ = rng.range_u64(0, u64::MAX);
        assert_eq!(rng.range_u64(5, 5), 5);
        assert_eq!(rng.range_u64(10, 3), 10);
    }

    #[test]
    fn chaos_runner_executes_stops_on_crash_and_restores_state() {
        struct CrashAtStep3 {
            n: usize,
            restored: bool,
        }
        impl ChaosExecutor for CrashAtStep3 {
            fn sleep(&mut self, _: Duration) {}
            fn apply_fault(&mut self, _: &FaultKind) -> Result<String> {
                self.n += 1;
                Ok(format!("step {}", self.n))
            }
            fn check_app_alive(&mut self, _: &str) -> Result<bool> {
                Ok(self.n < 3)
            }
            fn restore(&mut self, _: &str) -> Result<()> {
                self.restored = true;
                Ok(())
            }
        }

        let cfg = ChaosConfig {
            seed: 99,
            steps: 10,
            bundle_id: "com.example.App".into(),
            restore_after: true,
            stop_on_crash: true,
            ..Default::default()
        };
        let mut exec = CrashAtStep3 { n: 0, restored: false };
        let rep = run_chaos(&cfg, &mut exec).unwrap();
        assert_eq!(rep.executed_steps, 3);
        assert_eq!(rep.crashes_detected, 1);
        assert!(!rep.passed);
        assert!(rep.restored && exec.restored);

        // Dry run passes all steps cleanly
        let mut dry = DryRunExecutor::default();
        let ok_rep = run_chaos(&cfg, &mut dry).unwrap();
        assert!(ok_rep.passed);
        assert_eq!(ok_rep.executed_steps, 10);
        assert!(dry.restored_called);
    }
}
