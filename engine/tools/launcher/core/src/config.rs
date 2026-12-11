//! The configuration (repo root, Darling prefix, runtime, device, scratch; limits). Its one implementation is
//! cli/lib/config.sh, which the Makefile and build scripts source before any Rust is built: Rust reads what it settles
//! (environment > x86sim.env > limits.env > defaults).
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// What sourcing config.sh in `sh` gives: `env` what it exports, `all` every variable the shell then has (also
/// x86sim.env's plain assignments, from a second `set -a` pass)
pub struct Sourced {
    pub env: HashMap<String, String>,
    pub all: HashMap<String, String>,
}

/// config.sh sourced with `env` (None: this process's environment) plus `pre`
pub fn source(env: Option<&HashMap<String, String>>, pre: &[(String, String)]) -> anyhow::Result<Sourced> {
    let root = crate::aot::repo_root();
    let mut c = Command::new("sh");
    c.args(["-c", r#". "$1" >/dev/null 2>&1; env -0; printf '\001'; set -a; . "$1" >/dev/null 2>&1; env -0"#, "sh"]).arg(root.join("cli/lib/config.sh")).stdin(Stdio::null());
    if let Some(e) = env {
        c.env_clear().envs(e);
    }
    let out = c.env("X86SIM_ROOT", &root).envs(pre.iter().map(|(k, v)| (k, v))).output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (env, all) = text.split_once('\u{1}').ok_or_else(|| anyhow::anyhow!("cli/lib/config.sh: {}", String::from_utf8_lossy(&out.stderr).trim()))?;
    let kv = |t: &str| t.split('\0').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>();
    let mut env = kv(env);
    env.retain(|k, _| !matches!(k.as_str(), "_" | "SHLVL" | "PWD" | "OLDPWD"));
    Ok(Sourced { env, all: kv(all) })
}

/// What config.sh exports from `env` (None: this process's environment). Read each time: a long-lived process (the
/// hub) sees a changed limits.env.
pub fn load_with(env: Option<&HashMap<String, String>>) -> HashMap<String, String> {
    source(env, &[]).map(|s| s.env).unwrap_or_else(|_| env.cloned().unwrap_or_else(|| std::env::vars().collect()))
}

pub fn load() -> HashMap<String, String> {
    load_with(None)
}

/// One setting: this process's environment, else config.sh's (read once)
pub fn get(k: &str) -> Option<String> {
    static CFG: OnceLock<HashMap<String, String>> = OnceLock::new();
    let set = |v: &String| !v.is_empty();
    std::env::var(k).ok().filter(set).or_else(|| CFG.get_or_init(load).get(k).cloned().filter(set))
}

/// Makes this process's environment what sourcing config.sh made a shell's (x86sim does it first, for the tools it
/// runs in-process and the programs it starts). Before any thread starts.
pub fn apply() {
    let cfg = load();
    // limits config.sh dropped (X86SIM_LIMITS_FROM_FILE: an earlier read's, not the caller's)
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("X86SIM_") && !cfg.contains_key(k)) {
        std::env::remove_var(k);
    }
    for (k, v) in &cfg {
        if std::env::var(k).ok().as_ref() != Some(v) {
            std::env::set_var(k, v);
        }
    }
}
