//! WSL2 -> native Windows `mtlvk.exe stdio-mux` GPU bridge (Issue #25).
//!
//! On Windows 11 with a hardware Vulkan GPU (NVIDIA/AMD/Intel), WSL2 Linux guests only see CPU
//! `llvmpipe` (or Mesa `dzn` Vulkan 1.2, below metal2vulkan-runtime's Vulkan 1.3 floor).
//! Rather than routing over TCP (which triggers Windows Firewall popups and WSL2 NAT/loopback
//! quirks), this bridge spawns the native Windows `mtlvk.exe stdio-mux` binary directly via WSL2
//! Hyper-V vmbus interop (`DARWINKIT_HOST_MTLVK_EXE=/mnt/<drive>/.../mtlvk.exe`).
//!
//! Wire framing over stdin/stdout (both directions):
//!   `[conn_id: u32 LE][kind: u32 LE][len: u32 LE][payload: len bytes]`
//!   - `kind = 1` (`MUX_OPEN`): open logical VKMTL connection `conn_id` (payload = peer label)
//!   - `kind = 2` (`MUX_DATA`): one complete VKMTL message `[op:u32][size:u32][seq:u64][body]`
//!   - `kind = 3` (`MUX_CLOSE`): close logical connection `conn_id`
//!
//! Because `SCM_RIGHTS` file descriptors cannot cross the VM boundary, this bridge drains any
//! memfd attached to `VKMTL_BUF_NEW` and clears `has_fd = 0`; Windows `mtlvk.exe` returns
//! `caps = 0` in `HELLO` and `copied = 1` in `BUF_NEW` for non-private buffers, activating
//! `metalhostd`'s built-in selective `VKMTL_BUF_WRITE` / `VKMTL_BUF_READ` synchronization.

use crate::conn::{frame_expects_fd, peer_of, RecvBuf};
use crate::proto::BUF_NEW;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};

const MUX_OPEN: u32 = 1;
const MUX_DATA: u32 = 2;
const MUX_CLOSE: u32 = 3;
const MAX_MUX_FRAME: usize = 256 * 1024 * 1024;
const PIPE_BUF_CAP: usize = 256 * 1024;

struct MuxMsg {
    conn_id: u32,
    kind: u32,
    payload: Vec<u8>,
}

struct HostBanner {
    name: String,
    kind: String,
    driver: String,
    id: String,
    uuid: String,
    pci: String,
}

fn json_extract_str(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let bytes = line.as_bytes();
    let mut out = String::new();
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some(out);
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                other => out.push(other as char),
            }
        } else {
            out.push(b as char);
        }
        i += 1;
    }
    None
}

fn parse_banner(line: &str) -> Option<HostBanner> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    Some(HostBanner {
        name: json_extract_str(trimmed, "name")?,
        kind: json_extract_str(trimmed, "type")?,
        driver: json_extract_str(trimmed, "driver").unwrap_or_default(),
        id: json_extract_str(trimmed, "id").unwrap_or_default(),
        uuid: json_extract_str(trimmed, "uuid").unwrap_or_default(),
        pci: json_extract_str(trimmed, "pci").unwrap_or_default(),
    })
}

fn write_mux_msg(w: &mut impl Write, msg: &MuxMsg) -> io::Result<()> {
    let mut hdr = [0u8; 12];
    hdr[0..4].copy_from_slice(&msg.conn_id.to_le_bytes());
    hdr[4..8].copy_from_slice(&msg.kind.to_le_bytes());
    hdr[8..12].copy_from_slice(&(msg.payload.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    if !msg.payload.is_empty() {
        w.write_all(&msg.payload)?;
    }
    Ok(())
}

/// Attempts to serve `sock_path` by bridging VKMTL requests to the Windows host `mtlvk.exe stdio-mux`
/// over WSL2 Hyper-V vmbus interop.
///
/// Returns `Ok(false)` when bridging is disabled, `MTLVK_DEVICE_ID=cpu` is requested, or the host
/// binary is unavailable / reports a CPU-only adapter — allowing seamless fallback to local Linux
/// Lavapipe. Only returns `Ok(true)` if the bridge ran until shutdown (never returns on normal serve).
pub fn try_serve(sock_path: &str) -> Result<bool, String> {
    let Ok(host_exe) = std::env::var("DARWINKIT_HOST_MTLVK_EXE") else {
        return Ok(false);
    };
    let host_exe = host_exe.trim();
    if host_exe.is_empty() || host_exe == "0" {
        return Ok(false);
    }
    let want = crate::gpus::want();
    if want == "cpu" {
        eprintln!("mtlvk: MTLVK_DEVICE_ID=cpu requested; bypassing Windows host GPU bridge");
        return Ok(false);
    }
    if !Path::new(host_exe).exists() {
        eprintln!("mtlvk: DARWINKIT_HOST_MTLVK_EXE not found at {host_exe}; falling back to local Linux Vulkan");
        return Ok(false);
    }

    eprintln!("mtlvk: probing Windows host GPU bridge via {host_exe} stdio-mux");
    let mut cmd = Command::new(host_exe);
    cmd.arg("stdio-mux")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mtlvk: failed to spawn Windows host bridge ({host_exe}): {e}; falling back to local Linux Vulkan");
            return Ok(false);
        }
    };

    let child_stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
    };
    let child_stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
    };

    let mut stdout_reader = BufReader::with_capacity(PIPE_BUF_CAP, child_stdout);
    let mut banner_line = String::new();
    match stdout_reader.read_line(&mut banner_line) {
        Ok(0) | Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            eprintln!("mtlvk: Windows host bridge closed before GPU banner; falling back to local Linux Vulkan");
            return Ok(false);
        }
        Ok(_) => {}
    }
    let Some(banner) = parse_banner(&banner_line) else {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!(
            "mtlvk: invalid GPU banner from Windows host bridge ({}); falling back to local Linux Vulkan",
            banner_line.trim()
        );
        return Ok(false);
    };
    if banner.kind == "cpu" {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!(
            "mtlvk: Windows host bridge reported CPU adapter ({}); falling back to local Linux Lavapipe",
            banner.name
        );
        return Ok(false);
    }

    eprintln!(
        "mtlvk: Windows host hardware GPU bridge active: {} ({}, {}, {})",
        banner.name, banner.kind, banner.driver, banner.pci
    );

    let _ = std::fs::remove_file(sock_path);
    if let Some(dir) = Path::new(sock_path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    crate::gpus::record_raw(
        sock_path,
        &banner.id,
        &banner.uuid,
        &banner.pci,
        &banner.name,
        &banner.kind,
        &banner.driver,
    );
    let listener = UnixListener::bind(sock_path)
        .map_err(|e| format!("bind {sock_path}: {e}"))?;
    eprintln!("mtlvk: listening on {sock_path} (proxying to Windows host {})", banner.name);
    crate::bufstate::init(sock_path, &banner.name);
    crate::start_idle_exit(
        sock_path.to_string(),
        #[cfg(feature = "surface-diag")]
        None,
    );

    let (to_host_tx, to_host_rx) = mpsc::channel::<MuxMsg>();
    let conns: Arc<Mutex<HashMap<u32, Arc<Mutex<UnixStream>>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // Host stdin writer thread: coalesces bursts in a 256 KiB BufWriter before flushing across vmbus.
    std::thread::Builder::new()
        .name("wsl-mux-tx".into())
        .spawn(move || {
            let mut w = BufWriter::with_capacity(PIPE_BUF_CAP, child_stdin);
            while let Ok(first) = to_host_rx.recv() {
                if write_mux_msg(&mut w, &first).is_err() {
                    break;
                }
                let mut batched = 0usize;
                while batched < 64 {
                    match to_host_rx.try_recv() {
                        Ok(msg) => {
                            if write_mux_msg(&mut w, &msg).is_err() {
                                return;
                            }
                            batched += 1;
                        }
                        Err(_) => break,
                    }
                }
                if w.flush().is_err() {
                    break;
                }
            }
            let _ = w.flush();
        })
        .map_err(|e| format!("spawn wsl-mux-tx: {e}"))?;

    // Host stdout reader thread: routes VKMTL replies and async EV_CB_DONE events back to UnixStream clients.
    let conns_rx = conns.clone();
    std::thread::Builder::new()
        .name("wsl-mux-rx".into())
        .spawn(move || {
            let mut hdr = [0u8; 12];
            loop {
                if let Err(e) = stdout_reader.read_exact(&mut hdr) {
                    eprintln!("mtlvk: Windows host bridge stdout closed ({e}); exiting so watcher restarts");
                    let _ = child.kill();
                    let _ = child.wait();
                    std::process::exit(1);
                }
                let conn_id = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let kind = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
                let len = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
                if len > MAX_MUX_FRAME {
                    eprintln!("mtlvk: Windows host bridge oversized frame {len}; exiting");
                    let _ = child.kill();
                    let _ = child.wait();
                    std::process::exit(1);
                }
                let mut payload = vec![0u8; len];
                if len > 0 && stdout_reader.read_exact(&mut payload).is_err() {
                    eprintln!("mtlvk: Windows host bridge truncated frame; exiting");
                    let _ = child.kill();
                    let _ = child.wait();
                    std::process::exit(1);
                }
                match kind {
                    MUX_DATA => {
                        let writer_opt = conns_rx.lock().unwrap().get(&conn_id).cloned();
                        if let Some(writer) = writer_opt {
                            let mut guard = writer.lock().unwrap();
                            if guard.write_all(&payload).is_err() {
                                drop(guard);
                                conns_rx.lock().unwrap().remove(&conn_id);
                            }
                        }
                    }
                    MUX_CLOSE => {
                        if let Some(writer) = conns_rx.lock().unwrap().remove(&conn_id) {
                            let _ = writer.lock().unwrap().shutdown(Shutdown::Both);
                        }
                    }
                    _ => {}
                }
            }
        })
        .map_err(|e| format!("spawn wsl-mux-rx: {e}"))?;

    let next_id = AtomicU32::new(1);
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let conn_id = next_id.fetch_add(1, Ordering::Relaxed);
                let writer = match stream.try_clone() {
                    Ok(w) => Arc::new(Mutex::new(w)),
                    Err(e) => {
                        eprintln!("mtlvk: conn{conn_id}: clone stream: {e}");
                        continue;
                    }
                };
                conns.lock().unwrap().insert(conn_id, writer);
                let guard = crate::ConnGuard::new();
                let tx = to_host_tx.clone();
                let conns_c = conns.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("wconn{conn_id}"))
                    .spawn(move || {
                        let _g = guard;
                        let fd = stream.as_raw_fd();
                        let peer = peer_of(fd);
                        let _ = tx.send(MuxMsg {
                            conn_id,
                            kind: MUX_OPEN,
                            payload: peer.into_bytes(),
                        });
                        let mut rx = RecvBuf::new(fd);
                        loop {
                            let (hdr, hdr_start) = match rx.recv_header() {
                                Ok(h) => h,
                                Err(_) => break,
                            };
                            let op = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                            let size = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
                            if size + 16 > MAX_MUX_FRAME {
                                eprintln!("mtlvk: wconn{conn_id}: oversized VKMTL frame {size}");
                                break;
                            }
                            let mut frame = vec![0u8; 16 + size];
                            frame[..16].copy_from_slice(&hdr);
                            if size > 0 && rx.read_exact(&mut frame[16..]).is_err() {
                                break;
                            }
                            // Drain and immediately close any SCM_RIGHTS memfd sent with BUF_NEW / TEX_BIND_SURFACE.
                            let _passed = rx.take_fd_for_frame(
                                hdr_start,
                                frame_expects_fd(op, &frame[16..]),
                            );
                            // Clear has_fd in BUF_NEW so Windows host allocates a copied buffer cleanly.
                            if op == BUF_NEW && frame.len() >= 16 + 36 {
                                frame[16 + 32..16 + 36].copy_from_slice(&0u32.to_le_bytes());
                            }
                            if tx
                                .send(MuxMsg {
                                    conn_id,
                                    kind: MUX_DATA,
                                    payload: frame,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        conns_c.lock().unwrap().remove(&conn_id);
                        let _ = tx.send(MuxMsg {
                            conn_id,
                            kind: MUX_CLOSE,
                            payload: Vec::new(),
                        });
                    });
            }
            Err(e) => eprintln!("mtlvk: accept: {e}"),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_gpu_banner_json() {
        let line = r#"{"name":"NVIDIA GeForce RTX 2050","type":"discrete","driver":"NVIDIA 596.21","id":"abc,10de:25ad","uuid":"abc","pci":"10de:25ad","registry_id":123}"#;
        let b = parse_banner(line).expect("banner");
        assert_eq!(b.name, "NVIDIA GeForce RTX 2050");
        assert_eq!(b.kind, "discrete");
        assert_eq!(b.driver, "NVIDIA 596.21");
        assert_eq!(b.id, "abc,10de:25ad");
        assert_eq!(b.uuid, "abc");
        assert_eq!(b.pci, "10de:25ad");
    }
}
