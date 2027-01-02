//! The configuration (repo root, Darling prefix, runtime, device, scratch; limits).
//! Pure-Rust implementation matching `cli/lib/config.sh` precedence and defaults
//! (environment > x86sim.env > limits.env > defaults) without spawning `sh` or evaluating shell code.
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

/// What loading configuration gives: `env` what `config.sh` exports, `all` every variable settled
/// (including plain non-exported assignments in `x86sim.env`).
pub struct Sourced {
    pub env: HashMap<String, String>,
    pub all: HashMap<String, String>,
}

const KEYS: &[&str] = &[
    "X86SIM_ARCH",
    "X86SIM_PREFIX",
    "X86SIM_RUNTIME",
    "X86SIM_DEVICE",
    "X86SIM_STATE",
    "X86SIM_SCRATCH",
    "X86SIM_MTLVK",
    "X86SIM_MAC",
    "X86SIM_FM_RELAY",
    "X86SIM_SCREENS",
    "X86SIM_BOOT_SECS",
    "X86SIM_DPREFIX",
    "X86SIM_DARLING_BUILD",
    "X86SIM_METAL",
    "MTLVK_DEVICE",
    "MTLVK_DEVICE_ID",
    "VK_ICD_FILENAMES",
    "MESA_VK_DEVICE_SELECT",
    "DISPLAY",
    "X86SIM_MAX_DEVICES",
    "X86SIM_COUNT_WATCHES",
    "X86SIM_MIN_FREE_MEM",
    "X86SIM_MAX_LOAD",
    "X86SIM_TOTAL_MEM_MAX",
    "X86SIM_MEM_MAX",
    "X86SIM_CPU_QUOTA",
    "X86SIM_CPU_WEIGHT",
    "X86SIM_IO_MAX",
    "X86SIM_IO_BOOT_MAX",
    "X86SIM_IO_TEST_MAX",
    "X86SIM_IO_TEST_IOPS",
    "X86SIM_IO_IOPS",
    "X86SIM_DEVICE_SWAP",
];

const LIM_KEYS: &[&str] = &[
    "X86SIM_MAX_DEVICES",
    "X86SIM_COUNT_WATCHES",
    "X86SIM_MIN_FREE_MEM",
    "X86SIM_MAX_LOAD",
    "X86SIM_TOTAL_MEM_MAX",
    "X86SIM_MEM_MAX",
    "X86SIM_CPU_QUOTA",
    "X86SIM_CPU_WEIGHT",
    "X86SIM_IO_MAX",
    "X86SIM_IO_BOOT_MAX",
    "X86SIM_IO_TEST_MAX",
    "X86SIM_IO_TEST_IOPS",
    "X86SIM_IO_IOPS",
    "X86SIM_DEVICE_SWAP",
];

const ALWAYS_EXPORTED: &[&str] = &[
    "X86SIM_ARCH",
    "X86SIM_ROOT",
    "X86SIM_PREFIX",
    "X86SIM_RUNTIME",
    "X86SIM_DEVICE",
    "X86SIM_STATE",
    "X86SIM_SCRATCH",
    "X86SIM_MTLVK",
    "X86SIM_MAC",
    "X86SIM_FM_RELAY",
    "X86SIM_SCREENS",
    "X86SIM_BOOT_SECS",
    "X86SIM_DPREFIX",
    "X86SIM_DARLING_BUILD",
];

const OPT_EXPORTED: &[&str] = &[
    "X86SIM_METAL",
    "MTLVK_DEVICE",
    "MTLVK_DEVICE_ID",
    "VK_ICD_FILENAMES",
    "MESA_VK_DEVICE_SELECT",
    "X86SIM_MEM_MAX",
    "X86SIM_CPU_QUOTA",
    "X86SIM_CPU_WEIGHT",
    "X86SIM_IO_MAX",
    "X86SIM_IO_BOOT_MAX",
    "X86SIM_IO_TEST_MAX",
    "X86SIM_IO_TEST_IOPS",
    "X86SIM_IO_IOPS",
    "X86SIM_TOTAL_MEM_MAX",
    "X86SIM_MAX_DEVICES",
    "X86SIM_COUNT_WATCHES",
    "X86SIM_MIN_FREE_MEM",
    "X86SIM_MAX_LOAD",
    "X86SIM_DEVICE_SWAP",
];

fn is_valid_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else { return false };
    (first.is_ascii_alphabetic() || first == b'_') && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_limit_key(k: &str) -> bool {
    !k.is_empty()
        && k.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && LIM_KEYS.contains(&k)
}

/// Parses `X86SIM_LIMITS_FROM_FILE` into `(key, value)` pairs. Supports newline-delimited records
/// (preserving spaces inside values such as `X86SIM_IO_MAX=/dev/sda 400M`) and legacy space-delimited
/// records where subsequent tokens begin with a known limit key name.
fn parse_limits_from_file(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut push_record = |rec: &str| {
        if let Some((k, v)) = rec.split_once('=') {
            if is_limit_key(k) {
                out.push((k.to_string(), v.to_string()));
            }
        }
    };
    if raw.contains('\n') {
        for line in raw.lines() {
            push_record(line.trim_end_matches('\r'));
        }
        return out;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return out;
    }
    // Single-line: split only at whitespace boundaries immediately preceding `<KNOWN_LIM_KEY>=`.
    let bytes = trimmed.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if let Some(eq_rel) = trimmed[j..].find('=') {
                let cand = &trimmed[j..j + eq_rel];
                if is_limit_key(cand) {
                    push_record(&trimmed[start..i]);
                    start = j;
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
    push_record(&trimmed[start..]);
    out
}

/// Expands `$VAR`, `${VAR}`, `${VAR:-default}`, `${VAR-default}` using `vars`. Never executes commands.
fn expand_vars(input: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(input.len());
    let b = input.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() && matches!(b[i + 1], b'$' | b'"' | b'\\') {
            out.push(b[i + 1] as char);
            i += 2;
            continue;
        }
        if b[i] == b'$' {
            if i + 1 < b.len() && b[i + 1] == b'{' {
                // Find matching '}' (respecting single nesting level if any, e.g. ${A:-${B}})
                let mut depth = 1usize;
                let mut j = i + 2;
                while j < b.len() && depth > 0 {
                    if b[j] == b'$' && j + 1 < b.len() && b[j + 1] == b'{' {
                        depth += 1;
                        j += 2;
                        continue;
                    }
                    if b[j] == b'}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    j += 1;
                }
                if depth == 0 {
                    let inner = &input[i + 2..j];
                    if let Some((name, def)) = inner.split_once(":-") {
                        if is_valid_ident(name) {
                            match vars.get(name).filter(|v| !v.is_empty()) {
                                Some(v) => out.push_str(v),
                                None => out.push_str(&expand_vars(def, vars)),
                            }
                            i = j + 1;
                            continue;
                        }
                    } else if let Some((name, def)) = inner.split_once('-') {
                        if is_valid_ident(name) {
                            match vars.get(name) {
                                Some(v) => out.push_str(v),
                                None => out.push_str(&expand_vars(def, vars)),
                            }
                            i = j + 1;
                            continue;
                        }
                    } else if is_valid_ident(inner) {
                        if let Some(v) = vars.get(inner) {
                            out.push_str(v);
                        }
                        i = j + 1;
                        continue;
                    }
                }
            } else if i + 1 < b.len() && (b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'_') {
                let mut j = i + 2;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                let name = &input[i + 1..j];
                if let Some(v) = vars.get(name) {
                    out.push_str(v);
                }
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_value(raw: &str, vars: &HashMap<String, String>) -> String {
    let s = raw.trim_start_matches([' ', '\t']);
    if let Some(rest) = s.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return rest[..end].to_string();
        }
        return rest.to_string();
    }
    if let Some(rest) = s.strip_prefix('"') {
        let mut end = rest.len();
        let bytes = rest.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                end = i;
                break;
            }
            i += 1;
        }
        return expand_vars(&rest[..end], vars);
    }
    // Unquoted value: strip trailing `# comment` preceded by whitespace, and trailing whitespace.
    let mut end = s.len();
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut escaped = false;
    while i < bytes.len() {
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            end = i;
            break;
        }
        i += 1;
    }
    let trimmed = s[..end].trim_end_matches([' ', '\t']);
    let tilde = if trimmed == "~" {
        vars.get("HOME").cloned().unwrap_or_else(|| "~".into())
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = vars.get("HOME").map(String::as_str).unwrap_or("");
        format!("{home}/{rest}")
    } else {
        trimmed.to_string()
    };
    // Unescape `\ ` in unquoted values while expanding `$VAR`.
    let expanded = expand_vars(&tilde, vars);
    let mut out = String::with_capacity(expanded.len());
    let eb = expanded.as_bytes();
    let mut k = 0;
    while k < eb.len() {
        if eb[k] == b'\\' && k + 1 < eb.len() && eb[k + 1] == b' ' {
            out.push(' ');
            k += 2;
        } else {
            let ch = expanded[k..].chars().next().unwrap();
            out.push(ch);
            k += ch.len_utf8();
        }
    }
    out
}

/// Parses static `KEY=VALUE` / `export KEY=VALUE` assignments from an env file without executing shell code.
fn parse_env_file(path: &Path, vars: &mut HashMap<String, String>, exported: &mut HashSet<String>) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    for raw_line in text.lines() {
        let line = raw_line.trim_start_matches([' ', '\t']).trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (is_export, rest) = match line.strip_prefix("export") {
            Some(r) if r.starts_with([' ', '\t']) => (true, r.trim_start_matches([' ', '\t'])),
            _ => (false, line),
        };
        if let Some((k, v)) = rest.split_once('=') {
            let k = k.trim();
            if !is_valid_ident(k) {
                continue;
            }
            let val = parse_value(v, vars);
            vars.insert(k.to_string(), val);
            if is_export {
                exported.insert(k.to_string());
            }
        } else if is_export {
            // `export KEY1 KEY2`
            for tok in rest.split_whitespace() {
                if tok.starts_with('#') {
                    break;
                }
                if is_valid_ident(tok) && vars.contains_key(tok) {
                    exported.insert(tok.to_string());
                }
            }
        }
    }
}

fn non_empty<'a>(vars: &'a HashMap<String, String>, k: &str) -> Option<&'a str> {
    vars.get(k).map(String::as_str).filter(|v| !v.is_empty())
}

fn default_if_empty(vars: &mut HashMap<String, String>, k: &str, val: String) {
    if vars.get(k).is_none_or(String::is_empty) {
        vars.insert(k.to_string(), val);
    }
}

/// Settles configuration with `env` (`None`: this process's environment) plus `pre` overrides,
/// matching `cli/lib/config.sh` precedence and defaults in pure Rust.
pub fn source(env: Option<&HashMap<String, String>>, pre: &[(String, String)]) -> anyhow::Result<Sourced> {
    let root = crate::aot::repo_root();
    let mut vars: HashMap<String, String> = match env {
        Some(e) => e.clone(),
        None => std::env::vars().collect(),
    };
    let mut exported: HashSet<String> = vars.keys().cloned().collect();

    vars.insert("X86SIM_ROOT".into(), root.to_string_lossy().into_owned());
    exported.insert("X86SIM_ROOT".into());
    for (k, v) in pre {
        vars.insert(k.clone(), v.clone());
        exported.insert(k.clone());
    }

    // Drop limit values an earlier load exported only because limits.env / x86sim.env set them.
    if let Some(prev_limits) = vars.remove("X86SIM_LIMITS_FROM_FILE") {
        exported.remove("X86SIM_LIMITS_FROM_FILE");
        for (k, v) in parse_limits_from_file(&prev_limits) {
            if vars.get(&k).map(String::as_str) == Some(v.as_str()) {
                vars.remove(&k);
                exported.remove(&k);
            }
        }
    }

    // Save caller-provided values for all config keys (environment beats limits.env and x86sim.env).
    let mut saved: HashMap<&'static str, String> = HashMap::new();
    for &k in KEYS {
        if let Some(v) = vars.get(k) {
            saved.insert(k, v.clone());
        }
    }

    // Read host-wide limits.env, then checkout x86sim.env.
    let home = vars.get("HOME").cloned().unwrap_or_default();
    let xdg_config = non_empty(&vars, "XDG_CONFIG_HOME").map(str::to_string).unwrap_or_else(|| format!("{home}/.config"));
    let lim_path = non_empty(&vars, "X86SIM_LIMITS_CONFIG").map(str::to_string).unwrap_or_else(|| format!("{xdg_config}/x86sim/limits.env"));
    let root_str = vars.get("X86SIM_ROOT").cloned().unwrap_or_default();
    let cfg_path = non_empty(&vars, "X86SIM_CONFIG").map(str::to_string).unwrap_or_else(|| format!("{root_str}/x86sim.env"));

    if Path::new(&lim_path).is_file() {
        parse_env_file(Path::new(&lim_path), &mut vars, &mut exported);
    }
    if Path::new(&cfg_path).is_file() {
        parse_env_file(Path::new(&cfg_path), &mut vars, &mut exported);
    }

    // Restore caller-provided environment keys.
    for (k, v) in &saved {
        vars.insert((*k).to_string(), v.clone());
        exported.insert((*k).to_string());
    }

    // Apply defaults in the exact order of cli/lib/config.sh.
    let root_now = vars.get("X86SIM_ROOT").cloned().unwrap_or_default();
    let home_now = vars.get("HOME").cloned().unwrap_or_default();
    default_if_empty(&mut vars, "X86SIM_PREFIX", format!("{root_now}/darling-prefix"));
    default_if_empty(&mut vars, "X86SIM_ARCH", "arm64".into());
    default_if_empty(&mut vars, "X86SIM_RUNTIME", format!("{root_now}/runtimes/ios-27.2-24B8117-arm64/RuntimeRoot"));
    default_if_empty(&mut vars, "X86SIM_DEVICE", format!("{root_now}/var/device-a64"));
    default_if_empty(&mut vars, "X86SIM_STATE", format!("{root_now}/var/run"));

    if vars.get("X86SIM_SCRATCH").is_none_or(String::is_empty)
        && Path::new(&root_now).join("app").is_dir()
        && Path::new(&root_now).join("cli").symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
    {
        let xdg_cache = non_empty(&vars, "XDG_CACHE_HOME").map(str::to_string).unwrap_or_else(|| format!("{home_now}/.cache"));
        vars.insert("X86SIM_SCRATCH".into(), format!("{xdg_cache}/x86sim"));
    }
    default_if_empty(&mut vars, "X86SIM_SCRATCH", format!("{home_now}/scratch/x86sim"));
    default_if_empty(&mut vars, "X86SIM_MTLVK", format!("{root_now}/linux/mtlvk/target/release/mtlvk"));
    default_if_empty(&mut vars, "X86SIM_MAC", String::new());
    default_if_empty(&mut vars, "X86SIM_FM_RELAY", String::new());
    let scratch_now = vars.get("X86SIM_SCRATCH").cloned().unwrap_or_default();
    default_if_empty(&mut vars, "X86SIM_SCREENS", format!("{scratch_now}/screens"));
    default_if_empty(&mut vars, "X86SIM_BOOT_SECS", "86400".into());
    default_if_empty(&mut vars, "X86SIM_DARLING_BUILD", format!("{root_now}/external/darling/build"));
    let dprefix_def = non_empty(&vars, "DPREFIX").map(str::to_string).unwrap_or_else(|| format!("{home_now}/.darling"));
    default_if_empty(&mut vars, "X86SIM_DPREFIX", dprefix_def);

    for &k in ALWAYS_EXPORTED {
        exported.insert(k.to_string());
    }

    // Headless hosts lift boot disk cap to 400M unless explicitly configured.
    if !vars.contains_key("X86SIM_IO_BOOT_MAX")
        && non_empty(&vars, "DISPLAY").is_none()
        && non_empty(&vars, "WAYLAND_DISPLAY").is_none()
    {
        vars.insert("X86SIM_IO_BOOT_MAX".into(), "400M".into());
    }
    default_if_empty(&mut vars, "X86SIM_IO_TEST_MAX", "400M".into());
    default_if_empty(&mut vars, "X86SIM_IO_TEST_IOPS", "40000".into());

    for &k in OPT_EXPORTED {
        if vars.contains_key(k) {
            exported.insert(k.to_string());
        }
    }

    // Record limit keys settled from files/defaults (not the caller), newline-delimited so spaces stay intact.
    let mut from_file = Vec::new();
    for &k in LIM_KEYS {
        if saved.contains_key(k) {
            continue;
        }
        if let Some(v) = vars.get(k) {
            from_file.push(format!("{k}={v}"));
        }
    }
    vars.insert("X86SIM_LIMITS_FROM_FILE".into(), from_file.join("\n"));
    exported.insert("X86SIM_LIMITS_FROM_FILE".into());

    if !vars.contains_key("SIMFB_RING_LINUX") {
        let dev_path = non_empty(&vars, "A64_DEVICE")
            .or_else(|| vars.get("X86SIM_DEVICE").map(String::as_str))
            .unwrap_or("");
        let base = Path::new(dev_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let suffix = base.strip_prefix("device-").unwrap_or(&base);
        vars.insert("SIMFB_RING_LINUX".into(), format!("/dev/shm/x86sim-{suffix}-simfb.ring"));
        exported.insert("SIMFB_RING_LINUX".into());
    }

    let prefix_now = vars.get("X86SIM_PREFIX").cloned().unwrap_or_default();
    vars.insert("X86SIM_DARLING".into(), format!("{prefix_now}/bin/darling"));
    vars.insert("X86SIM_DVIEW".into(), "/Volumes/SystemRoot".into());
    exported.insert("X86SIM_DARLING".into());
    exported.insert("X86SIM_DVIEW".into());

    for dir_key in ["X86SIM_STATE", "X86SIM_SCRATCH"] {
        if let Some(d) = non_empty(&vars, dir_key) {
            let _ = std::fs::create_dir_all(d);
        }
    }

    let all = vars.clone();
    let env_map = vars
        .into_iter()
        .filter(|(k, _)| exported.contains(k.as_str()) && !matches!(k.as_str(), "_" | "SHLVL" | "PWD" | "OLDPWD"))
        .collect();
    Ok(Sourced { env: env_map, all })
}

/// What configuration exports from `env` (`None`: this process's environment). Read each time: a long-lived process
/// (the hub) sees a changed limits.env.
pub fn load_with(env: Option<&HashMap<String, String>>) -> HashMap<String, String> {
    source(env, &[]).map(|s| s.env).unwrap_or_else(|_| env.cloned().unwrap_or_else(|| std::env::vars().collect()))
}

pub fn load() -> HashMap<String, String> {
    load_with(None)
}

/// One setting: this process's environment, else config's (read once)
pub fn get(k: &str) -> Option<String> {
    static CFG: OnceLock<HashMap<String, String>> = OnceLock::new();
    let set = |v: &String| !v.is_empty();
    std::env::var(k).ok().filter(set).or_else(|| CFG.get_or_init(load).get(k).cloned().filter(set))
}

/// Raises RLIMIT_NOFILE soft limit up to `min(hard, 65536)` (matches `cli/lib/config.sh`, applied in-process).
fn raise_nofile_limit() {
    let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: valid mutable rlimit struct passed to getrlimit/setrlimit.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 {
            let target = if rl.rlim_max == libc::RLIM_INFINITY { 65536 } else { rl.rlim_max.min(65536) };
            if rl.rlim_cur < target {
                rl.rlim_cur = target;
                let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
            }
        }
    }
}

/// Makes this process's environment what loading config settles (x86sim does it first, for the tools it
/// runs in-process and the programs it starts). Before any thread starts.
pub fn apply() {
    raise_nofile_limit();
    let cfg = load();
    // limits config dropped (X86SIM_LIMITS_FROM_FILE: an earlier read's, not the caller's)
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("X86SIM_") && !cfg.contains_key(k)) {
        std::env::remove_var(k);
    }
    for (k, v) in &cfg {
        if std::env::var(k).ok().as_ref() != Some(v) {
            std::env::set_var(k, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_tmp(tag: &str) -> std::path::PathBuf {
        let mut rnd = [0u8; 8];
        rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut rnd);
        let d = std::env::temp_dir().join(format!("x86sim-cfg-{tag}-{}", crate::hex(&rnd)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn blocks_shell_eval_injection_and_preserves_spaces() {
        let d = mk_tmp("inj");
        let pwn = d.join("pwned");
        let lim = d.join("limits.env");
        let cfg = d.join("x86sim.env");
        std::fs::write(
            &lim,
            format!(
                "X86SIM_IO_MAX=\"/dev/sda 400M\"\n\
                 X86SIM_MEM_MAX=$(touch {})\n",
                pwn.display()
            ),
        )
        .unwrap();
        std::fs::write(&cfg, "X86SIM_AUDIO=1\nX86SIM_PREFIX=$X86SIM_ROOT/custom-darling\n").unwrap();

        let mut env = HashMap::new();
        env.insert("HOME".into(), d.to_string_lossy().into_owned());
        env.insert("X86SIM_STATE".into(), d.join("run").to_string_lossy().into_owned());
        env.insert("X86SIM_SCRATCH".into(), d.join("scratch").to_string_lossy().into_owned());
        env.insert("X86SIM_LIMITS_CONFIG".into(), lim.to_string_lossy().into_owned());
        env.insert("X86SIM_CONFIG".into(), cfg.to_string_lossy().into_owned());
        env.insert(
            "X86SIM_LIMITS_FROM_FILE".into(),
            format!("x}};touch {};true=1\n$(touch {})=1", pwn.display(), pwn.display()),
        );

        let s1 = source(Some(&env), &[]).unwrap();
        assert!(!pwn.exists(), "pure-Rust config loader must never execute shell payloads");
        assert_eq!(s1.env.get("X86SIM_IO_MAX").map(String::as_str), Some("/dev/sda 400M"));
        assert_eq!(s1.env.get("X86SIM_MEM_MAX").map(String::as_str), Some(format!("$(touch {})", pwn.display()).as_str()));
        // Plain assignment in x86sim.env is in `all`, not exported in `env`.
        assert_eq!(s1.all.get("X86SIM_AUDIO").map(String::as_str), Some("1"));
        assert!(!s1.env.contains_key("X86SIM_AUDIO"));
        // $X86SIM_ROOT expansion works.
        assert!(s1.env.get("X86SIM_PREFIX").unwrap().ends_with("/custom-darling"));

        // Second pass after clearing limits.env: space-containing X86SIM_IO_MAX recorded in
        // X86SIM_LIMITS_FROM_FILE is properly dropped, while caller override wins.
        std::fs::write(&lim, "").unwrap();
        let s2 = source(Some(&s1.env), &[]).unwrap();
        assert!(!s2.env.contains_key("X86SIM_IO_MAX"), "space-containing file limit must be dropped when removed from limits.env");

        let mut env_override = s1.env.clone();
        env_override.insert("X86SIM_IO_MAX".into(), "/dev/nvme0n1 800M".into());
        let s3 = source(Some(&env_override), &[]).unwrap();
        assert_eq!(s3.env.get("X86SIM_IO_MAX").map(String::as_str), Some("/dev/nvme0n1 800M"));

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn precedence_and_defaults_match_config_sh() {
        let d = mk_tmp("prec");
        let lim = d.join("limits.env");
        let cfg = d.join("x86sim.env");
        std::fs::write(&lim, "X86SIM_MAX_DEVICES=3\nX86SIM_MEM_MAX=8G\n").unwrap();
        std::fs::write(&cfg, "X86SIM_MEM_MAX=12G\n").unwrap();

        let mut env = HashMap::new();
        env.insert("HOME".into(), d.to_string_lossy().into_owned());
        env.insert("X86SIM_STATE".into(), d.join("run").to_string_lossy().into_owned());
        env.insert("X86SIM_SCRATCH".into(), d.join("scratch").to_string_lossy().into_owned());
        env.insert("X86SIM_LIMITS_CONFIG".into(), lim.to_string_lossy().into_owned());
        env.insert("X86SIM_CONFIG".into(), cfg.to_string_lossy().into_owned());

        // Headless (no DISPLAY / WAYLAND_DISPLAY): X86SIM_IO_BOOT_MAX defaults to 400M.
        let s = source(Some(&env), &[("A64_DEVICE".into(), "/var/device-a64-test".into())]).unwrap();
        assert_eq!(s.env.get("X86SIM_MAX_DEVICES").map(String::as_str), Some("3"));
        assert_eq!(s.env.get("X86SIM_MEM_MAX").map(String::as_str), Some("12G"));
        assert_eq!(s.env.get("X86SIM_IO_BOOT_MAX").map(String::as_str), Some("400M"));
        assert_eq!(s.env.get("X86SIM_IO_TEST_MAX").map(String::as_str), Some("400M"));
        assert_eq!(s.env.get("X86SIM_IO_TEST_IOPS").map(String::as_str), Some("40000"));
        assert_eq!(s.env.get("SIMFB_RING_LINUX").map(String::as_str), Some("/dev/shm/x86sim-a64-test-simfb.ring"));
        assert_eq!(s.env.get("X86SIM_DVIEW").map(String::as_str), Some("/Volumes/SystemRoot"));
        assert_eq!(s.env.get("X86SIM_ARCH").map(String::as_str), Some("arm64"));

        // Caller env overrides x86sim.env and limits.env; DISPLAY suppresses headless IO_BOOT_MAX.
        env.insert("X86SIM_MEM_MAX".into(), "16G".into());
        env.insert("DISPLAY".into(), ":0".into());
        let s2 = source(Some(&env), &[]).unwrap();
        assert_eq!(s2.env.get("X86SIM_MEM_MAX").map(String::as_str), Some("16G"));
        assert!(!s2.env.contains_key("X86SIM_IO_BOOT_MAX"));

        let _ = std::fs::remove_dir_all(&d);
    }
}
