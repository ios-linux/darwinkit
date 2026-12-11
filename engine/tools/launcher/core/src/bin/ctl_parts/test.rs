//! x86sim ctl test: XCTest / XCUITest / Swift Testing bundles in a device, as xcodebuild test-without-building
//! (core xctest/); the device: $X86SIM_DEVICE
pub fn main(a: Vec<String>) -> anyhow::Result<i32> {
    x86sim_core::xctest::main(a)
}
