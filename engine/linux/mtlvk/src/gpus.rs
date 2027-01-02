//! Which Vulkan device mtlvk serves on: the list (`mtlvk --list-gpus`), the choice (MTLVK_DEVICE_ID, MTLVK_DEVICE)
//! and the record of what it chose (`<socket>.gpu` beside its socket, read by the boot and the launcher).
//!
//! A GPU is named by its Vulkan deviceUUID, which the spec keeps the same across processes, reboots and driver
//! versions, with its PCI vendor:device as a fallback (RADV derives its UUID from the PCI address, so a card moved to
//! another slot gets a new one): MTLVK_DEVICE_ID="<uuid>,<vendor>:<device>" takes the first that matches. "cpu" is a
//! software device (lavapipe: everything on the CPU, no GPU at all), "auto" (or unset) mtlvk's own pick. The loader's
//! order, which MTLVK_DEVICE=<n> indexes, can change between boots.

use metal2vulkan_runtime::PhysicalDevice;
use std::io::Write;

pub struct Gpu {
    pub index: usize,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    /// discrete | integrated | virtual | cpu | other
    pub kind: &'static str,
    pub driver: String,
    pub uuid: String,
    /// above metal2vulkan-runtime's floor
    pub usable: bool,
    /// human-readable reason when below floor (empty when usable)
    pub floor_error: String,
    /// Each item of the floor the device lacks, in the runtime's words (`floor::Missing`'s Display); empty when usable
    pub missing: Vec<String>,
}

impl Gpu {
    pub fn pci(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor_id, self.device_id)
    }
    /// The setting's form: the UUID, then vendor:device
    pub fn id(&self) -> String {
        format!("{},{}", self.uuid, self.pci())
    }
    fn json(&self, auto: bool) -> String {
        let missing = self.missing.iter().map(|m| json_str(m)).collect::<Vec<_>>().join(",");
        if self.floor_error.is_empty() {
            format!(
                "{{\"index\":{},\"id\":{},\"uuid\":{},\"pci\":{},\"name\":{},\"type\":{},\"driver\":{},\"usable\":{},\"auto\":{},\"missing\":[{}]}}",
                self.index,
                json_str(&self.id()),
                json_str(&self.uuid),
                json_str(&self.pci()),
                json_str(&self.name),
                json_str(self.kind),
                json_str(&self.driver),
                self.usable,
                auto,
                missing
            )
        } else {
            format!(
                "{{\"index\":{},\"id\":{},\"uuid\":{},\"pci\":{},\"name\":{},\"type\":{},\"driver\":{},\"usable\":{},\"auto\":{},\"missing\":[{}],\"floor_error\":{}}}",
                self.index,
                json_str(&self.id()),
                json_str(&self.uuid),
                json_str(&self.pci()),
                json_str(&self.name),
                json_str(self.kind),
                json_str(&self.driver),
                self.usable,
                auto,
                missing,
                json_str(&self.floor_error)
            )
        }
    }
}

/// A JSON string (quotes, backslashes and control characters escaped)
pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn uuid_str(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// What mtlvk was asked for: MTLVK_DEVICE_ID, else MTLVK_DEVICE's index, else auto (the boot's key for it, core boot/mtlvk.rs, says
/// the same, to tell whether a running mtlvk serves the GPU a boot wants)
pub fn want() -> String {
    match std::env::var("MTLVK_DEVICE_ID").map(|v| v.trim().to_string()) {
        Ok(v) if !v.is_empty() && v != "auto" => v,
        _ => match std::env::var("MTLVK_DEVICE").ok().and_then(|v| v.trim().parse::<usize>().ok()) {
            Some(n) => format!("index:{n}"),
            None => "auto".into(),
        },
    }
}

/// Strips Windows extended-length verbatim prefixes (`\\?\UNC\server\share` -> `\\server\share`,
/// `\\?\C:\foo` -> `C:\foo`) returned by `std::fs::canonicalize` on Windows.
fn strip_win_verbatim_prefix(path: &std::path::Path) -> std::path::PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        return std::path::PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return std::path::PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Canonicalized `std::env::current_exe()` so WinGet `Links\mtlvk.exe` symlinks resolve to the real
/// package directory containing `../lavapipe` and portable cache directories.
pub(crate) fn canonical_current_exe() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
    Some(strip_win_verbatim_prefix(&resolved))
}

/// The lavapipe that comes with x86Sim (build/lavapipe.sh: Mesa's CPU Vulkan driver with LLVM linked in, and a copy of
/// the Vulkan loader): `<mtlvk's dir>/../lavapipe`, which is linux/mtlvk/target/lavapipe in a checkout and in an
/// AppImage's payload
fn bundled_dir() -> Option<std::path::PathBuf> {
    let exe = canonical_current_exe()?;
    let d = exe.parent()?.parent()?.join("lavapipe");
    d.join("lvp_icd.json").exists().then_some(d)
}

/// $XDG_DATA_HOME, else ~/.local/share (or %LOCALAPPDATA%\darwinkit on Windows)
fn data_home() -> Option<std::path::PathBuf> {
    #[cfg(unix)]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".local/share")))
    }
    #[cfg(windows)]
    {
        std::env::var_os("DARWINKIT_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(|d| std::path::Path::new(&d).join("darwinkit")))
    }
}

/// Whether a lavapipe is installed where the Vulkan loader looks by itself (the distribution's package)
#[cfg(unix)]
fn system_lavapipe() -> bool {
    let mut dirs: Vec<std::path::PathBuf> = ["/usr/share/vulkan/icd.d", "/usr/local/share/vulkan/icd.d", "/etc/vulkan/icd.d"].iter().map(Into::into).collect();
    if let Some(d) = data_home() {
        dirs.push(d.join("vulkan/icd.d"));
    }
    dirs.iter().filter_map(|d| std::fs::read_dir(d).ok()).flatten().flatten().any(|e| e.file_name().to_string_lossy().starts_with("lvp_icd"))
}

#[cfg(windows)]
fn system_lavapipe() -> bool {
    false
}

/// A software Vulkan driver's manifest to add to the loader's search: MTLVK_LAVAPIPE_ICD, else
/// $XDG_DATA_HOME/x86sim/lavapipe/lvp_icd.json (a user's own unpacked lavapipe), else the one that comes with
/// x86Sim (skipped when `skip_if_system` is true and the distribution already ships one, so `--list-gpus` does
/// not list two CPU devices).
fn lavapipe_icd_for(skip_if_system: bool) -> Option<String> {
    if let Some(p) = std::env::var_os("MTLVK_LAVAPIPE_ICD").filter(|p| !p.is_empty()) {
        return Some(p.to_string_lossy().into_owned());
    }
    if let Some(p) = data_home().map(|d| d.join("x86sim/lavapipe/lvp_icd.json")).filter(|p| p.exists()) {
        return Some(p.to_string_lossy().into_owned());
    }
    #[cfg(windows)]
    if let Some(p) = data_home().map(|d| d.join("lavapipe/lvp_icd.json")).filter(|p| p.exists()) {
        return Some(p.to_string_lossy().into_owned());
    }
    if skip_if_system && system_lavapipe() {
        return None;
    }
    bundled_dir().map(|d| d.join("lvp_icd.json").to_string_lossy().into_owned())
}

/// A host with no Vulkan loader at all (a server, a container): load the copy beside the bundled lavapipe, so the
/// runtime's own dlopen of "libvulkan.so.1" finds it loaded (glibc matches a loaded library by its soname)
#[cfg(unix)]
fn ensure_loader() {
    // SAFETY: dlopen of a library by name; the handle is kept for the life of the process (never closed)
    unsafe {
        if !libc::dlopen(c"libvulkan.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL).is_null() {
            return;
        }
        let Some(lib) = bundled_dir().map(|d| d.join("libvulkan.so.1")).filter(|p| p.exists()) else { return };
        let Ok(c) = std::ffi::CString::new(lib.to_string_lossy().as_bytes()) else { return };
        if libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL).is_null() {
            eprintln!("mtlvk: no Vulkan loader on this computer, and {} did not load", lib.display());
        }
    }
}

#[cfg(windows)]
fn ensure_loader() {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> isize;
    }
    let to_wide = |s: &std::ffi::OsStr| -> Vec<u16> { s.encode_wide().chain(std::iter::once(0)).collect() };
    // SAFETY: LoadLibraryW loads system vulkan-1.dll (NVIDIA/AMD/Intel) or bundled fallback using UTF-16 paths.
    unsafe {
        let sys = to_wide(std::ffi::OsStr::new("vulkan-1.dll"));
        if LoadLibraryW(sys.as_ptr()) != 0 {
            return;
        }
        let Some(lib) = bundled_dir().map(|d| d.join("vulkan-1.dll")).filter(|p| p.exists()) else { return };
        let wide = to_wide(lib.as_os_str());
        if LoadLibraryW(wide.as_ptr()) == 0 {
            eprintln!("mtlvk: no Vulkan loader on this computer, and {} did not load", lib.display());
        }
    }
}

/// Appends `icd` to a loader-path env value (`VK_ADD_DRIVER_FILES`) separated by `sep` if not already present.
/// Returns `Some(updated)` when the value changed, or `None` when `icd` was already listed.
fn append_icd_to_env(existing: &str, icd: &str, sep: char) -> Option<String> {
    if icd.is_empty() || existing.split(sep).any(|p| p == icd) {
        return None;
    }
    let mut v = existing.to_string();
    if !v.is_empty() {
        v.push(sep);
    }
    v.push_str(icd);
    Some(v)
}

/// True when `mtlvk` should retry Vulkan instance/device discovery with the bundled Lavapipe ICD added
/// (darwinkit#95: default `auto` mode on headless Linux/CI hosts with no system Vulkan driver installed, or
/// `cpu` mode when the distribution's own Lavapipe is below the runtime's floor).
pub fn should_retry_with_lavapipe(want: &str, has_usable: bool) -> bool {
    matches!(want, "auto" | "cpu") && !has_usable
}

/// Registers the bundled/user Lavapipe ICD into `VK_ADD_DRIVER_FILES` (loading bundled `libvulkan` if needed).
/// When `skip_if_system` is false, falls back to the bundled Mesa Lavapipe even if an older system `lvp_icd`
/// exists. Returns `true` if a new ICD path was added so callers know a retry can discover a new device.
pub fn add_bundled_lavapipe_icd(skip_if_system: bool) -> bool {
    ensure_loader();
    let Some(icd) = lavapipe_icd_for(skip_if_system) else { return false };
    let sep = if cfg!(windows) { ';' } else { ':' };
    let existing = std::env::var("VK_ADD_DRIVER_FILES").unwrap_or_default();
    let Some(updated) = append_icd_to_env(&existing, &icd, sep) else {
        return false;
    };
    // Called during single-threaded startup before opening a Vulkan device.
    std::env::set_var("VK_ADD_DRIVER_FILES", updated);
    true
}

/// Before the Vulkan instance: let the loader also find a lavapipe that is not installed system-wide, when the list
/// or a CPU device is wanted (a GPU choice or `auto` with a hardware GPU does not load it eagerly; `auto` falls
/// back via [`add_bundled_lavapipe_icd`] only when no usable system Vulkan device exists, darwinkit#95).
pub fn prepare_loader(listing: bool) {
    let w = want();
    if !(listing || w == "cpu" || w == "auto") {
        return;
    }
    ensure_loader();
    if listing || w == "cpu" {
        let _ = add_bundled_lavapipe_icd(true);
    }
}

/// Every Vulkan device, in the loader's order
pub fn describe(instance: &ash::Instance, physical: &[PhysicalDevice]) -> Vec<Gpu> {
    physical
        .iter()
        .enumerate()
        .map(|(index, p)| {
            let mut id = ash::vk::PhysicalDeviceIDProperties::default();
            let mut driver = ash::vk::PhysicalDeviceDriverProperties::default();
            let mut props = ash::vk::PhysicalDeviceProperties2::default().push_next(&mut id).push_next(&mut driver);
            // SAFETY: a query of the instance's own physical device (Vulkan 1.2 queries; the instance is 1.3)
            unsafe { instance.get_physical_device_properties2(p.raw(), &mut props) };
            let pr = props.properties;
            use ash::vk::PhysicalDeviceType as T;
            let kind = match pr.device_type {
                T::DISCRETE_GPU => "discrete",
                T::INTEGRATED_GPU => "integrated",
                T::VIRTUAL_GPU => "virtual",
                T::CPU => "cpu",
                _ => "other",
            };
            let s = |c: Result<&std::ffi::CStr, _>| c.map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
            let (dn, di) = (s(driver.driver_name_as_c_str()), s(driver.driver_info_as_c_str()));
            let (usable, floor_error, missing) = match p.check() {
                Ok(_) => (true, String::new(), Vec::new()),
                Err(m) => {
                    let items: Vec<String> = m.missing.iter().map(|x| x.to_string()).collect();
                    let summary = items.join("; ");
                    (false, summary, items)
                }
            };
            Gpu {
                index,
                name: s(pr.device_name_as_c_str()),
                vendor_id: pr.vendor_id,
                device_id: pr.device_id,
                kind,
                driver: if di.is_empty() || dn.contains(&di) { dn } else { format!("{dn} {di}") },
                uuid: uuid_str(&id.device_uuid),
                usable,
                floor_error,
                missing,
            }
        })
        .collect()
}

/// mtlvk's own pick among the usable: a discrete GPU, else an integrated one, else the first; a CPU device last
fn auto(g: &[Gpu]) -> Option<usize> {
    let rank = |k: &str| match k {
        "discrete" => 0,
        "integrated" => 1,
        "cpu" => 3,
        _ => 2,
    };
    g.iter().filter(|g| g.usable).min_by_key(|g| (rank(g.kind), g.index)).map(|g| g.index)
}

/// The device `want` names among the usable, None when it names none of them
fn named(g: &[Gpu], want: &str) -> Option<usize> {
    let ok = || g.iter().filter(|g| g.usable);
    if want == "cpu" {
        return ok().find(|g| g.kind == "cpu").map(|g| g.index);
    }
    if let Some(n) = want.strip_prefix("index:") {
        // MTLVK_DEVICE=<n>: the n-th usable one, in the loader's order (as before)
        return n.parse::<usize>().ok().and_then(|n| ok().nth(n)).map(|g| g.index);
    }
    // each part in turn: "<vendor>:<device>" (hex), else a UUID (dashes and case aside)
    let norm = |s: &str| s.trim().to_ascii_lowercase().replace('-', "");
    want.split(',').map(norm).filter(|w| !w.is_empty()).find_map(|w| {
        let hit = |g: &&Gpu| if w.contains(':') { g.pci() == w } else { norm(&g.uuid) == w };
        ok().find(hit).map(|g| g.index)
    })
}

/// The index mtlvk serves on, and a note when the choice named no usable device (then it is auto's)
pub fn pick(g: &[Gpu], want: &str) -> Option<(usize, Option<String>)> {
    if want == "auto" {
        return auto(g).map(|i| (i, None));
    }
    match named(g, want) {
        Some(i) => Some((i, None)),
        None => auto(g).map(|i| (i, Some(format!("no usable Vulkan device matches {want}: mtlvk's own pick instead")))),
    }
}

fn probe_for_listing() -> Result<Vec<Gpu>, String> {
    prepare_loader(true);
    let probe = || -> Result<Vec<Gpu>, String> {
        let instance = metal2vulkan_runtime::Instance::new(&[]).map_err(|e| format!("Vulkan instance: {e}"))?;
        let physical = instance.physical_devices().map_err(|e| format!("physical devices: {e}"))?;
        Ok(describe(instance.raw().1, &physical))
    };
    let mut res = probe();
    let has_usable_cpu = res.as_ref().is_ok_and(|g| g.iter().any(|x| x.usable && x.kind == "cpu"));
    if !has_usable_cpu && add_bundled_lavapipe_icd(false) {
        drop(res);
        res = probe();
    }
    res
}

/// `mtlvk --list-gpus`: every Vulkan device as a JSON array on stdout (no device is opened)
pub fn list() -> Result<(), String> {
    let mut out = own_stdout();
    let g = probe_for_listing()?;
    let a = auto(&g);
    let rows: Vec<String> = g.iter().map(|x| x.json(Some(x.index) == a)).collect();
    writeln!(out, "[{}]", rows.join(",\n ")).map_err(|e| format!("stdout: {e}"))
}

/// The process's stdout for mtlvk's own answer, with fd 1 sent to stderr from here on: a Vulkan driver loaded in this
/// process may print to stdout (Intel's WDDM library under WSL 2's Dozen prints "dllPath = ..." lines while devices are
/// listed), which would break `--list-gpus`'s JSON for the launcher.
#[cfg(unix)]
fn own_stdout() -> Box<dyn std::io::Write> {
    use std::os::fd::FromRawFd;
    // SAFETY: dup / dup2 of the process's standard descriptors, before any other thread starts.
    unsafe {
        let saved = libc::dup(libc::STDOUT_FILENO);
        if saved < 0 {
            return Box::new(std::io::stdout());
        }
        if libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0 {
            libc::close(saved);
            return Box::new(std::io::stdout());
        }
        Box::new(std::fs::File::from_raw_fd(saved))
    }
}

#[cfg(not(unix))]
fn own_stdout() -> Box<dyn std::io::Write> {
    Box::new(std::io::stdout())
}

/// `mtlvk --floor`: every Vulkan device and, for one below metal2vulkan-runtime's floor, each item it lacks.
pub fn floor() -> Result<(), String> {
    let mut out = own_stdout();
    let g = probe_for_listing()?;
    let report = if g.is_empty() { "no Vulkan device\n".to_string() } else { floor_report(&g) };
    out.write_all(report.as_bytes()).map_err(|e| format!("stdout: {e}"))
}

fn floor_report(g: &[Gpu]) -> String {
    let mut o = String::new();
    for x in g {
        o.push_str(&format!("{}: {} ({}, {}, {})\n", x.index, x.name, x.kind, x.driver, x.pci()));
        if x.missing.is_empty() {
            o.push_str("   above the floor\n");
        } else {
            let n = x.missing.len();
            o.push_str(&format!("   below the floor: lacks {n} item{}\n", if n == 1 { "" } else { "s" }));
            for m in &x.missing {
                o.push_str(&format!("   - {m}\n"));
            }
        }
    }
    o
}

/// `<socket>.gpu` (mtlvk.sock -> mtlvk.gpu): the device this mtlvk serves on and what it was asked for, so a boot or
/// the launcher shares it only with phones that want the same GPU
pub fn record(sock: &str, g: &Gpu) {
    record_raw(sock, &g.id(), &g.uuid, &g.pci(), &g.name, g.kind, &g.driver);
}

/// Writes `<socket>.gpu` from raw GPU identity fields (used by both local Vulkan and the WSL2 host GPU bridge).
pub fn record_raw(sock: &str, id: &str, uuid: &str, pci: &str, name: &str, kind: &str, driver: &str) {
    let path = std::path::Path::new(sock).with_extension("gpu");
    let body = format!(
        "{{\"want\":{},\"id\":{},\"uuid\":{},\"pci\":{},\"name\":{},\"type\":{},\"driver\":{},\"pid\":{}}}\n",
        json_str(&want()),
        json_str(id),
        json_str(uuid),
        json_str(pci),
        json_str(name),
        json_str(kind),
        json_str(driver),
        std::process::id()
    );
    let tmp = path.with_extension("gpu.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn g(index: usize, kind: &'static str, uuid: &str, v: u32, d: u32) -> Gpu {
        Gpu { index, name: format!("g{index}"), vendor_id: v, device_id: d, kind, driver: String::new(), uuid: uuid.into(), usable: true, floor_error: String::new(), missing: Vec::new() }
    }
    #[test]
    fn picks() {
        let l = vec![
            g(0, "integrated", "00000000-7a00-0000-0000-000000000000", 0x1002, 0x13c0),
            g(1, "cpu", "6d657361-3236-2e32-2e35-000000000000", 0x10005, 0),
            g(2, "discrete", "db9f2c19-5281-1700-f6e4-7ed08fa734f0", 0x10de, 0x2b85),
        ];
        assert_eq!(pick(&l, "auto").unwrap(), (2, None));
        assert_eq!(pick(&l, "cpu").unwrap(), (1, None));
        assert_eq!(pick(&l, "00000000-7a00-0000-0000-000000000000,1002:13c0").unwrap(), (0, None));
        // the UUID changed (another PCI slot): vendor:device
        assert_eq!(pick(&l, "11111111-7a00-0000-0000-000000000000,1002:13c0").unwrap(), (0, None));
        assert_eq!(pick(&l, "DB9F2C1952811700F6E47ED08FA734F0").unwrap(), (2, None));
        assert_eq!(pick(&l, "index:0").unwrap(), (0, None));
        assert!(pick(&l, "ffffffff-0000-0000-0000-000000000000").unwrap().1.is_some());
        assert_eq!(l[2].id(), "db9f2c19-5281-1700-f6e4-7ed08fa734f0,10de:2b85");
    }

    #[test]
    fn auto_lavapipe_fallback_policy_and_env_append() {
        assert!(should_retry_with_lavapipe("auto", false));
        assert!(!should_retry_with_lavapipe("auto", true));
        assert!(should_retry_with_lavapipe("cpu", false));
        assert!(!should_retry_with_lavapipe("cpu", true));
        assert!(!should_retry_with_lavapipe("index:0", false));
        assert!(!should_retry_with_lavapipe("db9f2c19-5281-1700-f6e4-7ed08fa734f0,10de:2b85", false));

        assert_eq!(append_icd_to_env("", "/opt/lvp_icd.json", ':').as_deref(), Some("/opt/lvp_icd.json"));
        assert_eq!(
            append_icd_to_env("/usr/share/icd/a.json", "/opt/lvp_icd.json", ':').as_deref(),
            Some("/usr/share/icd/a.json:/opt/lvp_icd.json")
        );
        assert_eq!(append_icd_to_env("/opt/lvp_icd.json", "/opt/lvp_icd.json", ':'), None);
        assert_eq!(append_icd_to_env("/a.json:/opt/lvp_icd.json:/b.json", "/opt/lvp_icd.json", ':'), None);
        assert_eq!(
            append_icd_to_env(r"C:\icd\a.json", r"C:\dk\lavapipe\lvp_icd.json", ';').as_deref(),
            Some(r"C:\icd\a.json;C:\dk\lavapipe\lvp_icd.json")
        );
        assert_eq!(append_icd_to_env("", "", ':'), None);
    }

    #[test]
    fn strip_win_verbatim_prefix_handles_drive_and_unc() {
        assert_eq!(
            strip_win_verbatim_prefix(std::path::Path::new(r"\\?\C:\dk\bin\mtlvk.exe")),
            std::path::PathBuf::from(r"C:\dk\bin\mtlvk.exe")
        );
        assert_eq!(
            strip_win_verbatim_prefix(std::path::Path::new(r"\\?\UNC\srv\share\mtlvk.exe")),
            std::path::PathBuf::from(r"\\srv\share\mtlvk.exe")
        );
        assert_eq!(
            strip_win_verbatim_prefix(std::path::Path::new(r"\\?\unc\srv\share\mtlvk.exe")),
            std::path::PathBuf::from(r"\\srv\share\mtlvk.exe")
        );
        assert_eq!(
            strip_win_verbatim_prefix(std::path::Path::new("/opt/darwinkit/bin/mtlvk")),
            std::path::PathBuf::from("/opt/darwinkit/bin/mtlvk")
        );
    }
}
