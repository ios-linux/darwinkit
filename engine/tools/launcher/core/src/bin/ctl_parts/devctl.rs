//! x86sim ctl devctl CMD ARGS: simctl's device settings / erase / clone / app logs on the configured device (core
//! devctl.rs). Ctrl-C ends pbsync and a followed log with status 0.
use anyhow::Result;
use x86sim_core::{devctl, devlife};

pub fn main(args: Vec<String>) -> Result<i32> {
    let dev = devlife::configured_device();
    let Some((cmd, rest)) = args.split_first() else { return Err(x86sim_core::exit::fail(2, "usage: x86sim ctl devctl CMD ARGS (--help: the commands)")) };
    if matches!(cmd.as_str(), "pbsync" | "applog") {
        super::catch(&[libc::SIGINT]);
    }
    let (mut out, mut err, mut stdin) = (std::io::stdout(), std::io::stderr(), std::io::stdin());
    Ok(devctl::run(&dev, cmd, rest, &mut devctl::Io { out: &mut out, err: &mut err, stdin: &mut stdin, stop: &super::stopped }))
}
