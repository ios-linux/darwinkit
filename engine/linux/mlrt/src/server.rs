//! Host `mlrt` RPC daemon speaking `simml_proto.h`:
//!   - Unix (`AF_UNIX` + `SCM_RIGHTS` `memfd` `mmap` zero-copy shared arenas & `IOSurface` buffers!)
//!   - Windows (`TcpListener` loopback transport with identical `simml_proto` binary framing)

use crate::backend::MlEngine;
use crate::mmhost_llm::MmhostLlmAdapter;
use crate::proto::{
    decode_model_load_req, SimmlArenaRegReq, SimmlBufKind, SimmlDType, SimmlHeader,
    SimmlInferReqHeader, SimmlInferRespHeader, SimmlModelLoadResp, SimmlOp, SimmlPingResp,
    SimmlStatus, SimmlTensorDesc, SIMML_HEADER_SIZE, SIMML_MAGIC, SIMML_MAX_TENSORS,
    SIMML_PROTO_VERSION, SIMML_TENSOR_DESC_SIZE,
};
use crate::tensor::{bgra8_iosurface_to_nchw_f32, f16_to_f32, f32_to_f16, MlError, Tensor};
#[cfg(unix)]
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

// ---------------------------------------------------------------------------------------------------------
// Zero-copy shared-memory arena mapping (Unix MAP_SHARED memfd)

#[cfg(unix)]
pub(crate) struct MappedArena {
    ptr: *mut u8,
    map_len: usize,
    data_offset: usize,
    data_len: usize,
    fd: std::os::unix::io::RawFd,
}

#[cfg(unix)]
unsafe impl Send for MappedArena {}
#[cfg(unix)]
unsafe impl Sync for MappedArena {}

#[cfg(unix)]
impl MappedArena {
    /// H6-hardened fd mapper:
    /// 1. Validates `fstat(fd).st_size >= offset + len` (prevents SIGBUS DoS from short FDs!).
    /// 2. Aligns `mmap` offset down to system page size (`page_off = offset & !(page_size - 1)`)
    ///    so unaligned sub-page offsets (e.g., IOSurface plane offsets) succeed cleanly.
    /// 3. Maps read-only input FDs with `PROT_READ` (`writable = false`) and RW arenas with `PROT_READ | PROT_WRITE`.
    pub(crate) fn map_fd(
        fd: std::os::unix::io::RawFd,
        len: usize,
        offset: u64,
        writable: bool,
    ) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero-length arena"));
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if st.st_size < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "negative fd size"));
        }
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "fd range overflow"))?;
        if end > st.st_size as u64 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "mapped range exceeds fd size (SIGBUS guard)",
            ));
        }

        let ps_raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size: u64 = if ps_raw > 0 { ps_raw as u64 } else { 4096 };
        let page_off = offset & !(page_size - 1);
        let delta = usize::try_from(offset - page_off)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "page delta overflow"))?;
        let map_len = delta
            .checked_add(len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "map_len overflow"))?;
        let prot = if writable {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                prot,
                libc::MAP_SHARED,
                fd,
                page_off as libc::off_t,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { ptr: p as *mut u8, map_len, data_offset: delta, data_len: len, fd })
    }

    pub(crate) fn read_slice(&self, offset: u64, byte_len: u64) -> Option<&[u8]> {
        let off = usize::try_from(offset).ok()?;
        let len = usize::try_from(byte_len).ok()?;
        let end = off.checked_add(len)?;
        if end > self.data_len {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(self.ptr.add(self.data_offset + off), len) })
    }

    pub(crate) fn write_slice(&self, offset: u64, src: &[u8]) -> bool {
        let Ok(off) = usize::try_from(offset) else {
            return false;
        };
        let Some(end) = off.checked_add(src.len()) else {
            return false;
        };
        if end > self.data_len {
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.add(self.data_offset + off), src.len());
        }
        true
    }
}

#[cfg(unix)]
impl Drop for MappedArena {
    fn drop(&mut self) {
        unsafe {
            if !self.ptr.is_null() && self.map_len > 0 {
                libc::munmap(self.ptr as *mut libc::c_void, self.map_len);
            }
            if self.fd >= 0 {
                libc::close(self.fd);
            }
        }
    }
}

pub struct ServerState {
    pub engine: MlEngine,
    pub llm: MmhostLlmAdapter,
    #[cfg(unix)]
    arenas: HashMap<u32, MappedArena>,
}

impl ServerState {
    pub fn new() -> Self {
        let engine = MlEngine::new();
        let llm = MmhostLlmAdapter::from_probe(&engine.probe);
        Self {
            engine,
            llm,
            #[cfg(unix)]
            arenas: HashMap::new(),
        }
    }
}

impl Default for ServerState {
    fn default() -> Self {
        Self::new()
    }
}

fn decode_tensor_bytes(desc: &SimmlTensorDesc, raw: &[u8]) -> Result<Tensor, MlError> {
    let dtype = SimmlDType::from_u32(desc.dtype)
        .ok_or_else(|| MlError::InvalidShape(format!("unknown dtype {}", desc.dtype)))?;
    let shape = desc.shape_vec();
    match dtype {
        SimmlDType::Fp32 => {
            if raw.len() % 4 != 0 {
                return Err(MlError::InvalidShape("fp32 buffer not multiple of 4".into()));
            }
            let data: Vec<f32> = raw
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            Tensor::from_vec(shape, data)
        }
        SimmlDType::Fp16 => {
            if raw.len() % 2 != 0 {
                return Err(MlError::InvalidShape("fp16 buffer not multiple of 2".into()));
            }
            let data: Vec<f32> = raw
                .chunks_exact(2)
                .map(|c| f16_to_f32(u16::from_le_bytes([c[0], c[1]])))
                .collect();
            Tensor::from_vec(shape, data)
        }
        SimmlDType::Bgra8IoSurface => {
            if shape.len() != 4 {
                return Err(MlError::InvalidShape("BGRA8 IOSurface requires 4D [1,4,H,W]".into()));
            }
            let h = shape[2];
            let w = shape[3];
            let bpr = (desc.strides[0] as usize).max(w * 4);
            bgra8_iosurface_to_nchw_f32(raw, w, h, bpr, [0.485, 0.456, 0.406], [0.229, 0.224, 0.225])
        }
        _ => Err(MlError::UnsupportedOp(format!("dtype {dtype:?} not supported in graph runner"))),
    }
}

fn encode_tensor_bytes(dtype: SimmlDType, tensor: &Tensor) -> Result<Vec<u8>, MlError> {
    match dtype {
        SimmlDType::Fp32 => {
            let mut out = Vec::with_capacity(tensor.data.len() * 4);
            for &v in &tensor.data {
                out.extend_from_slice(&v.to_le_bytes());
            }
            Ok(out)
        }
        SimmlDType::Fp16 => {
            let mut out = Vec::with_capacity(tensor.data.len() * 2);
            for &v in &tensor.data {
                out.extend_from_slice(&f32_to_f16(v).to_le_bytes());
            }
            Ok(out)
        }
        _ => Err(MlError::UnsupportedOp(format!("output dtype {dtype:?} unsupported"))),
    }
}

/// Core protocol request dispatcher shared by Unix (`SCM_RIGHTS` zero-copy) and Windows transports.
pub fn handle_request(
    state: &mut ServerState,
    hdr: &SimmlHeader,
    payload: &[u8],
    #[cfg(unix)] attached_fd: Option<std::os::unix::io::RawFd>,
) -> (SimmlStatus, Vec<u8>) {
    let Some(op) = SimmlOp::from_u16(hdr.op) else {
        #[cfg(unix)]
        if let Some(fd) = attached_fd {
            unsafe { libc::close(fd) };
        }
        return (SimmlStatus::ErrInvalidArg, Vec::new());
    };

    match op {
        SimmlOp::Ping => {
            #[cfg(unix)]
            if let Some(fd) = attached_fd {
                unsafe { libc::close(fd) };
            }
            let resp = SimmlPingResp {
                backend_id: state.engine.probe.selected.id(),
                caps_mask: state.engine.probe.caps_mask(),
                max_arena_bytes: 1024 * 1024 * 1024,
                proto_flags: 1,
            };
            (SimmlStatus::Ok, resp.encode().to_vec())
        }
        SimmlOp::ArenaRegister => {
            let Some(req) = SimmlArenaRegReq::decode(payload) else {
                #[cfg(unix)]
                if let Some(fd) = attached_fd {
                    unsafe { libc::close(fd) };
                }
                return (SimmlStatus::ErrInvalidArg, Vec::new());
            };
            #[cfg(unix)]
            {
                let Some(fd) = attached_fd else {
                    return (SimmlStatus::ErrInvalidArg, Vec::new());
                };
                let Ok(len) = usize::try_from(req.byte_len) else {
                    unsafe { libc::close(fd) };
                    return (SimmlStatus::ErrInvalidArg, Vec::new());
                };
                match MappedArena::map_fd(fd, len, req.fd_offset, true) {
                    Ok(mapped) => {
                        state.arenas.insert(req.arena_id, mapped);
                        (SimmlStatus::Ok, Vec::new())
                    }
                    Err(_) => {
                        unsafe { libc::close(fd) };
                        (SimmlStatus::ErrIo, Vec::new())
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let _ = req;
                (SimmlStatus::ErrUnsupported, Vec::new())
            }
        }
        SimmlOp::ArenaUnregister => {
            #[cfg(unix)]
            if let Some(fd) = attached_fd {
                unsafe { libc::close(fd) };
            }
            if payload.len() < 4 {
                return (SimmlStatus::ErrInvalidArg, Vec::new());
            }
            let aid = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            #[cfg(unix)]
            {
                state.arenas.remove(&aid);
            }
            #[cfg(not(unix))]
            {
                let _ = aid;
            }
            (SimmlStatus::Ok, Vec::new())
        }
        SimmlOp::ModelLoad => {
            #[cfg(unix)]
            if let Some(fd) = attached_fd {
                unsafe { libc::close(fd) };
            }
            let Some((_flags, spec)) = decode_model_load_req(payload) else {
                return (SimmlStatus::ErrInvalidArg, Vec::new());
            };
            match state.engine.load_model(&spec) {
                Ok((model_id, n_in, n_out)) => {
                    let resp = SimmlModelLoadResp {
                        model_id,
                        backend_id: state.engine.probe.selected.id(),
                        input_count: n_in as u32,
                        output_count: n_out as u32,
                    };
                    (SimmlStatus::Ok, resp.encode().to_vec())
                }
                Err(MlError::UnsupportedOp(_)) => (SimmlStatus::ErrUnsupported, Vec::new()),
                Err(_) => (SimmlStatus::ErrInvalidArg, Vec::new()),
            }
        }
        SimmlOp::ModelUnload => {
            #[cfg(unix)]
            if let Some(fd) = attached_fd {
                unsafe { libc::close(fd) };
            }
            if payload.len() < 4 {
                return (SimmlStatus::ErrInvalidArg, Vec::new());
            }
            let mid = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            let _ = state.engine.unload_model(mid);
            (SimmlStatus::Ok, Vec::new())
        }
        SimmlOp::Infer => {
            let t0 = Instant::now();
            #[cfg(unix)]
            let mut scm_fd = attached_fd;
            #[cfg(unix)]
            let cleanup_fd = |fd_opt: &mut Option<std::os::unix::io::RawFd>| {
                if let Some(fd) = fd_opt.take() {
                    unsafe { libc::close(fd) };
                }
            };

            let Some(ireq) = SimmlInferReqHeader::decode(payload) else {
                #[cfg(unix)]
                cleanup_fd(&mut scm_fd);
                return (SimmlStatus::ErrInvalidArg, Vec::new());
            };
            let n_in = ireq.num_inputs as usize;
            let n_out = ireq.num_outputs as usize;
            if n_in != 1 || n_out != 1 || n_in + n_out > SIMML_MAX_TENSORS {
                #[cfg(unix)]
                cleanup_fd(&mut scm_fd);
                return (SimmlStatus::ErrInvalidArg, Vec::new());
            }
            let descs_end = 16 + (n_in + n_out) * SIMML_TENSOR_DESC_SIZE;
            if descs_end > payload.len() {
                #[cfg(unix)]
                cleanup_fd(&mut scm_fd);
                return (SimmlStatus::ErrInvalidArg, Vec::new());
            }
            let Some(in_desc) = SimmlTensorDesc::decode(&payload[16..16 + SIMML_TENSOR_DESC_SIZE]) else {
                #[cfg(unix)]
                cleanup_fd(&mut scm_fd);
                return (SimmlStatus::ErrInvalidArg, Vec::new());
            };
            let Some(out_desc) = SimmlTensorDesc::decode(
                &payload[16 + SIMML_TENSOR_DESC_SIZE..16 + 2 * SIMML_TENSOR_DESC_SIZE],
            ) else {
                #[cfg(unix)]
                cleanup_fd(&mut scm_fd);
                return (SimmlStatus::ErrInvalidArg, Vec::new());
            };
            let inline_data = &payload[descs_end..];

            let in_tensor_res: Result<Tensor, SimmlStatus> = match SimmlBufKind::from_u32(in_desc.kind) {
                Some(SimmlBufKind::Inline) => {
                    let off = usize::try_from(in_desc.offset).unwrap_or(usize::MAX);
                    let len = usize::try_from(in_desc.byte_len).unwrap_or(usize::MAX);
                    match off.checked_add(len).and_then(|e| inline_data.get(off..e)) {
                        Some(sl) => decode_tensor_bytes(&in_desc, sl).map_err(|_| SimmlStatus::ErrInvalidArg),
                        None => Err(SimmlStatus::ErrInvalidArg),
                    }
                }
                #[cfg(unix)]
                Some(SimmlBufKind::Arena) => match state.arenas.get(&in_desc.arena_id) {
                    Some(arena) => match arena.read_slice(in_desc.offset, in_desc.byte_len) {
                        Some(sl) => decode_tensor_bytes(&in_desc, sl).map_err(|_| SimmlStatus::ErrInvalidArg),
                        None => Err(SimmlStatus::ErrInvalidArg),
                    },
                    None => Err(SimmlStatus::ErrNotFound),
                },
                #[cfg(unix)]
                Some(SimmlBufKind::ScmFd) => match scm_fd.take() {
                    Some(fd) => match usize::try_from(in_desc.byte_len)
                        .ok()
                        .and_then(|len| MappedArena::map_fd(fd, len, in_desc.offset, false).ok())
                    {
                        Some(mapped) => match mapped.read_slice(0, in_desc.byte_len) {
                            Some(sl) => decode_tensor_bytes(&in_desc, sl).map_err(|_| SimmlStatus::ErrInvalidArg),
                            None => Err(SimmlStatus::ErrInvalidArg),
                        },
                        None => {
                            unsafe { libc::close(fd) };
                            Err(SimmlStatus::ErrIo)
                        }
                    },
                    None => Err(SimmlStatus::ErrInvalidArg),
                },
                #[cfg(not(unix))]
                Some(SimmlBufKind::Arena | SimmlBufKind::ScmFd) => Err(SimmlStatus::ErrUnsupported),
                None => Err(SimmlStatus::ErrInvalidArg),
            };

            #[cfg(unix)]
            cleanup_fd(&mut scm_fd);

            let input_tensor = match in_tensor_res {
                Ok(t) => t,
                Err(st) => return (st, Vec::new()),
            };

            let out_tensor = match state.engine.infer(ireq.model_id, &input_tensor) {
                Ok(t) => t,
                Err(MlError::UnsupportedOp(_)) => return (SimmlStatus::ErrUnsupported, Vec::new()),
                Err(MlError::ModelNotFound(_)) => return (SimmlStatus::ErrNotFound, Vec::new()),
                Err(MlError::InvalidShape(_)) => return (SimmlStatus::ErrInvalidArg, Vec::new()),
            };

            let out_dtype = SimmlDType::from_u32(out_desc.dtype).unwrap_or(SimmlDType::Fp32);
            let out_bytes = match encode_tensor_bytes(out_dtype, &out_tensor) {
                Ok(b) => b,
                Err(_) => return (SimmlStatus::ErrUnsupported, Vec::new()),
            };

            let exec_ns = t0.elapsed().as_nanos() as u64;
            match SimmlBufKind::from_u32(out_desc.kind) {
                #[cfg(unix)]
                Some(SimmlBufKind::Arena) => {
                    let ok = state
                        .arenas
                        .get(&out_desc.arena_id)
                        .is_some_and(|a| out_bytes.len() as u64 <= out_desc.byte_len && a.write_slice(out_desc.offset, &out_bytes));
                    if !ok {
                        return (SimmlStatus::ErrInvalidArg, Vec::new());
                    }
                    let resp = SimmlInferRespHeader {
                        exec_ns,
                        backend_id: state.engine.probe.selected.id(),
                        inline_bytes: 0,
                    };
                    (SimmlStatus::Ok, resp.encode().to_vec())
                }
                Some(SimmlBufKind::Inline) => {
                    let resp = SimmlInferRespHeader {
                        exec_ns,
                        backend_id: state.engine.probe.selected.id(),
                        inline_bytes: out_bytes.len() as u32,
                    };
                    let mut body = Vec::with_capacity(16 + out_bytes.len());
                    body.extend_from_slice(&resp.encode());
                    body.extend_from_slice(&out_bytes);
                    (SimmlStatus::Ok, body)
                }
                _ => (SimmlStatus::ErrInvalidArg, Vec::new()),
            }
        }
        SimmlOp::LlmGenerate => {
            #[cfg(unix)]
            if let Some(fd) = attached_fd {
                unsafe { libc::close(fd) };
            }
            match state.llm.generate_structured("", None) {
                Ok(text) => (SimmlStatus::Ok, text.into_bytes()),
                Err(st) => (st, Vec::new()),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Unix AF_UNIX + SCM_RIGHTS transport

#[cfg(unix)]
pub mod unix_transport {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    pub fn send_frame_with_fd(stream: &UnixStream, hdr: &SimmlHeader, payload: &[u8], fd: Option<RawFd>) -> io::Result<()> {
        let raw_hdr = hdr.encode();
        if let Some(send_fd) = fd {
            let mut iov = libc::iovec {
                iov_base: raw_hdr.as_ptr() as *mut libc::c_void,
                iov_len: raw_hdr.len(),
            };
            let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
            let mut cbuf = vec![0usize; space.div_ceil(std::mem::size_of::<usize>())];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1 as _;
            msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = space as _;
            unsafe {
                let cm = libc::CMSG_FIRSTHDR(&msg);
                (*cm).cmsg_level = libc::SOL_SOCKET;
                (*cm).cmsg_type = libc::SCM_RIGHTS;
                (*cm).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
                std::ptr::copy_nonoverlapping(
                    &send_fd as *const RawFd as *const u8,
                    libc::CMSG_DATA(cm),
                    std::mem::size_of::<RawFd>(),
                );
            }
            let mut sent = 0usize;
            while sent < raw_hdr.len() {
                let n = if sent == 0 {
                    unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) }
                } else {
                    unsafe {
                        libc::send(
                            stream.as_raw_fd(),
                            raw_hdr[sent..].as_ptr() as *const libc::c_void,
                            raw_hdr.len() - sent,
                            0,
                        )
                    }
                };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::WriteZero, "peer closed"));
                }
                sent += n as usize;
            }
        } else {
            let mut s = stream;
            s.write_all(&raw_hdr)?;
        }
        if !payload.is_empty() {
            let mut s = stream;
            s.write_all(payload)?;
        }
        Ok(())
    }

    pub fn recv_frame_with_fd(stream: &mut UnixStream) -> io::Result<(SimmlHeader, Vec<u8>, Option<RawFd>)> {
        let mut raw_hdr = [0u8; SIMML_HEADER_SIZE];
        let mut got = 0usize;
        let mut received_fd: Option<RawFd> = None;

        while got < SIMML_HEADER_SIZE {
            let mut iov = libc::iovec {
                iov_base: raw_hdr[got..].as_mut_ptr() as *mut libc::c_void,
                iov_len: SIMML_HEADER_SIZE - got,
            };
            let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
            let mut cbuf = vec![0usize; space.div_ceil(std::mem::size_of::<usize>())];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1 as _;
            msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = space as _;

            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            let recv_flags = libc::MSG_CMSG_CLOEXEC;
            #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
            let recv_flags = 0;

            let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, recv_flags) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if let Some(fd) = received_fd.take() {
                    unsafe { libc::close(fd) };
                }
                return Err(e);
            }
            if n == 0 {
                if let Some(fd) = received_fd.take() {
                    unsafe { libc::close(fd) };
                }
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
            }
            got += n as usize;

            let need_cmsg_len = unsafe { libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize };
            unsafe {
                let mut cm = libc::CMSG_FIRSTHDR(&msg);
                while !cm.is_null() {
                    if (*cm).cmsg_level == libc::SOL_SOCKET
                        && (*cm).cmsg_type == libc::SCM_RIGHTS
                        && ((*cm).cmsg_len as usize) >= need_cmsg_len
                    {
                        let mut fd: RawFd = -1;
                        std::ptr::copy_nonoverlapping(
                            libc::CMSG_DATA(cm),
                            &mut fd as *mut RawFd as *mut u8,
                            std::mem::size_of::<RawFd>(),
                        );
                        if fd >= 0 {
                            if let Some(prev) = received_fd.replace(fd) {
                                libc::close(prev);
                            }
                        }
                    }
                    cm = libc::CMSG_NXTHDR(&msg, cm);
                }
            }
        }

        let Some(hdr) = SimmlHeader::decode(&raw_hdr) else {
            if let Some(fd) = received_fd.take() {
                unsafe { libc::close(fd) };
            }
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid simml header"));
        };
        let mut payload = vec![0u8; hdr.payload_len as usize];
        if !payload.is_empty() {
            if let Err(e) = stream.read_exact(&mut payload) {
                if let Some(fd) = received_fd.take() {
                    unsafe { libc::close(fd) };
                }
                return Err(e);
            }
        }
        Ok((hdr, payload, received_fd))
    }

    pub fn handle_connection(mut stream: UnixStream, state: Arc<Mutex<ServerState>>) {
        while let Ok((hdr, payload, fd)) = recv_frame_with_fd(&mut stream) {
            let (status, resp_body) = {
                let mut guard = state.lock().unwrap();
                handle_request(&mut guard, &hdr, &payload, fd)
            };
            let resp_hdr = SimmlHeader {
                magic: SIMML_MAGIC,
                version: SIMML_PROTO_VERSION,
                op: hdr.op,
                seq: hdr.seq,
                payload_len: resp_body.len() as u32,
                status: status as i32,
            };
            if send_frame_with_fd(&stream, &resp_hdr, &resp_body, None).is_err() {
                break;
            }
        }
    }

    pub fn serve_unix(sock_path: &Path) -> io::Result<()> {
        if sock_path.exists() {
            let _ = std::fs::remove_file(sock_path);
        }
        let listener = UnixListener::bind(sock_path)?;
        let state = Arc::new(Mutex::new(ServerState::new()));
        for conn in listener.incoming() {
            let stream = conn?;
            let st = Arc::clone(&state);
            std::thread::spawn(move || handle_connection(stream, st));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------
// Cross-platform TCP loopback transport (Windows & portable fallback)

pub mod tcp_transport {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    pub fn send_frame(stream: &mut TcpStream, hdr: &SimmlHeader, payload: &[u8]) -> io::Result<()> {
        stream.write_all(&hdr.encode())?;
        if !payload.is_empty() {
            stream.write_all(payload)?;
        }
        Ok(())
    }

    pub fn recv_frame(stream: &mut TcpStream) -> io::Result<(SimmlHeader, Vec<u8>)> {
        let mut raw_hdr = [0u8; SIMML_HEADER_SIZE];
        stream.read_exact(&mut raw_hdr)?;
        let hdr = SimmlHeader::decode(&raw_hdr)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid simml header"))?;
        let mut payload = vec![0u8; hdr.payload_len as usize];
        if !payload.is_empty() {
            stream.read_exact(&mut payload)?;
        }
        Ok((hdr, payload))
    }

    pub fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<ServerState>>) {
        while let Ok((hdr, payload)) = recv_frame(&mut stream) {
            let (status, resp_body) = {
                let mut guard = state.lock().unwrap();
                #[cfg(unix)]
                {
                    handle_request(&mut guard, &hdr, &payload, None)
                }
                #[cfg(not(unix))]
                {
                    handle_request(&mut guard, &hdr, &payload)
                }
            };
            let resp_hdr = SimmlHeader {
                magic: SIMML_MAGIC,
                version: SIMML_PROTO_VERSION,
                op: hdr.op,
                seq: hdr.seq,
                payload_len: resp_body.len() as u32,
                status: status as i32,
            };
            if send_frame(&mut stream, &resp_hdr, &resp_body).is_err() {
                break;
            }
        }
    }

    pub fn serve_tcp(bind_addr: &str) -> io::Result<()> {
        let listener = TcpListener::bind(bind_addr)?;
        let state = Arc::new(Mutex::new(ServerState::new()));
        for conn in listener.incoming() {
            let stream = conn?;
            let st = Arc::clone(&state);
            std::thread::spawn(move || handle_connection(stream, st));
        }
        Ok(())
    }
}
