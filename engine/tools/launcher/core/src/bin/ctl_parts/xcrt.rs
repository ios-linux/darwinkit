//! x86sim ctl xcrt: Apple's xcresulttool run in a booted device (core xctest::xcrt): `x86sim xcresulttool ARGS`,
//! `setup --xip Xcode.xip`, `check [--json]`, `_batch` (argument lists as JSON on stdin)
pub fn main(a: Vec<String>) -> anyhow::Result<i32> {
    x86sim_core::xctest::xcrt::main(a)
}
