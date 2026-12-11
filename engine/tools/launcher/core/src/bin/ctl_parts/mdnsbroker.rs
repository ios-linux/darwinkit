//! x86sim ctl mdnsbroker --listen ADDR [--token-env VAR] [--allow-unauthenticated]:
//! opt-in Bonjour discovery broker linking multiple x86sim mdnsresponder instances on one host or across hosts (e.g. WireGuard).
use anyhow::{bail, Context, Result};

#[derive(clap::Parser)]
struct Args {
    /// TCP listen address (e.g. 127.0.0.1:15353 or 10.77.0.1:15353)
    #[arg(long, default_value = "127.0.0.1:15353")]
    listen: String,
    /// Environment variable carrying the shared broker token (default X86SIM_MDNS_TOKEN)
    #[arg(long, default_value = "X86SIM_MDNS_TOKEN")]
    token_env: String,
    /// Explicitly allow unauthenticated loopback-only operation when no token is configured
    #[arg(long, default_value_t = false)]
    allow_unauthenticated: bool,
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim ctl mdnsbroker", a);
    let token = std::env::var(&a.token_env).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if token.is_none() && !a.allow_unauthenticated {
        bail!("{} is unset or empty; set it or pass --allow-unauthenticated explicitly", a.token_env);
    }
    x86sim_core::services::mdns::run_broker(&a.listen, token).with_context(|| a.listen.clone())?;
    Ok(0)
}
