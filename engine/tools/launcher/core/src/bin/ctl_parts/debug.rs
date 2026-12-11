//! x86sim ctl debug: `x86sim debug [PHONE]`, LLDB on an app in the phone (core debug.rs)
use anyhow::Result;
use clap::Parser;
use serde_json::json;
use std::os::unix::process::CommandExt;
use x86sim_core::debug::{self, Lldb, Request};
use x86sim_core::exit::{code, fail};
use x86sim_core::simctl::Dev;

/// lldb: the Swift toolchain's when there is one (set up on first use, or x86sim dev setup lldb), else /usr/bin/lldb.
/// X86SIM_LLDB=/path/to/lldb uses that one; X86SIM_SWIFT_LLDB=0 skips the Swift lldb.
#[derive(Parser)]
struct Args {
    /// bundle id or Darwin pid
    target: Option<String>,
    /// relaunch the app stopped before dyld runs, then attach (breakpoints in main, initializers, +load)
    #[arg(long, conflicts_with = "wait")]
    launch: bool,
    /// attach as soon as the app runs (you start it)
    #[arg(long)]
    wait: bool,
    /// a .dSYM (or its DWARF file) or an unstripped executable
    #[arg(long)]
    symbols: Option<String>,
    /// run the -o commands and exit; else an interactive lldb
    #[arg(long)]
    batch: bool,
    #[arg(short = 'o', value_name = "CMD")]
    cmds: Vec<String>,
    /// start the MCP server's background session on TARGET (JSON)
    #[arg(long)]
    start: bool,
    /// one command in the session (JSON)
    #[arg(long, value_name = "COMMAND")]
    cmd: Option<String>,
    #[arg(long, default_value_t = 30.0)]
    timeout: f64,
    /// end the session; the app runs on (JSON)
    #[arg(long)]
    stop: bool,
    #[arg(long, hide = true, value_name = "CONFIG")]
    serve_session: Option<String>,
    /// passed to lldb
    #[arg(last = true)]
    extra: Vec<String>,
}

fn run(a: Args) -> Result<i32> {
    if let Some(cfg) = a.serve_session {
        debug::serve(&serde_json::from_str(&cfg)?)?;
        return Ok(0);
    }
    let dev = Dev::configured();
    let ask = |req, t| debug::ask(&dev, &req, t).map(|l| println!("{l}"));
    if let Some(c) = a.cmd {
        return ask(json!({"cmd": c, "timeout": a.timeout}), a.timeout).map(|_| 0);
    }
    if a.stop {
        return ask(json!({"cmd": "__stop__"}), 10.0).map(|_| 0);
    }
    let target = a.target.ok_or_else(|| fail(2, "x86sim debug: BUNDLEID or PID needed (--help)"))?;
    let ll = Lldb::choose()?;
    let at = debug::prepare(&dev, &Request { target: &target, launch: a.launch, wait: a.wait, symbols: a.symbols.as_deref() }, &ll)?;
    if a.start {
        println!("{}", debug::start(&dev, &at, &ll, &a.cmds)?);
        return Ok(0);
    }
    let mut c = ll.command(&ll.lldb);
    c.args(a.batch.then_some("-b"));
    for cmd in at.setup.iter().chain(&a.cmds) {
        c.args(["-o", cmd]);
    }
    let e = c.args(a.extra).exec();
    Err(anyhow::anyhow!("{}: {e}", ll.lldb.display()))
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim debug", a);
    let session = a.start || a.cmd.is_some() || a.stop;
    run(a).or_else(|e| match code(&e) {
        // the session modes answer JSON, failures too
        c if session && c != 2 => {
            println!("{}", json!({"ok": false, "error": format!("{e:#}")}));
            Ok(1)
        }
        c => Err(fail(c, format!("x86sim debug: {e:#}"))),
    })
}
