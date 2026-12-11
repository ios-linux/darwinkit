// SDK-free Objective-C/C probe verifying ARM64 iOS Simulator & Device Mach-O codegen on Linux.
int hello_ios_linux_add(int a, int b) {
    return a + b;
}

unsigned int hello_ios_linux_abi_tag(void) {
#if defined(__APPLE__) && defined(__aarch64__)
    return 0xA6410527u;
#else
    return 0u;
#endif
}
