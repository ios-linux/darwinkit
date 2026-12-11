#[cfg(target_os = "macos")]
extern "C" {
    fn hello_macos_framework_probe() -> u32;
}

fn main() {
    #[cfg(target_os = "macos")]
    let probe = unsafe { hello_macos_framework_probe() };
    #[cfg(not(target_os = "macos"))]
    let probe = 0u32;

    println!("HelloMacOSLinux universal binary ready (probe={probe})");
}
