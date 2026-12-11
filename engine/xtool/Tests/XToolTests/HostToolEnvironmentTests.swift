import PackLib
import Testing

@Test(arguments: ["/host/lib:/opt/lib", ""])
func restoresSavedHostPathExactly(_ saved: String) {
    let source = [
        "LD_LIBRARY_PATH": "/app/usr/lib", "XTOOL_HOST_LD_LIBRARY_PATH": saved,
        "OPTION_A_HOST_LD_LIBRARY_PATH": "legacy", "XTOOL_ACTOOL": "/tools/assets",
    ]
    var expected = source
    expected["LD_LIBRARY_PATH"] = saved
    #expect(HostToolEnvironment.sanitized(source) == expected)
}

@Test func stripsOnlyTheAppImageLibraryDirectory() {
    let source = [
        "LD_LIBRARY_PATH": ":/app/usr/lib:/usr/lib:/app/usr/lib64:/app/usr/lib:", "APPDIR": "/app",
        "XTOOL_IBTOOL": "custom", "PATH": "/tools",
    ]
    var expected = source
    expected["LD_LIBRARY_PATH"] = ":/usr/lib:/app/usr/lib64:"
    #expect(HostToolEnvironment.sanitized(source) == expected)
    #expect(HostToolEnvironment.sanitized(["APPDIR": "/app", "LD_LIBRARY_PATH": "/app/usr/lib"]) == ["APPDIR": "/app"])
    let ordinary = ["LD_LIBRARY_PATH": "/opt/app/usr/lib"]
    #expect(HostToolEnvironment.sanitized(ordinary) == ordinary)
    #expect(HostToolEnvironment.sanitized(ordinary, extractedRoot: "/opt/app").isEmpty)
    let extractedUsr = ["LD_LIBRARY_PATH": "/opt/app/usr/lib:/custom/lib"]
    #expect(HostToolEnvironment.sanitized(extractedUsr, extractedRoot: "/opt/app/usr") == ["LD_LIBRARY_PATH": "/custom/lib"])
    let legacy = ["OPTION_A_HOST_LD_LIBRARY_PATH": "/saved"]
    #expect(HostToolEnvironment.sanitized(legacy) == ["OPTION_A_HOST_LD_LIBRARY_PATH": "/saved", "LD_LIBRARY_PATH": "/saved"])
}
