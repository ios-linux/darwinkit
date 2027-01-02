//! Binary wire protocol matching `engine/host/libsimml/simml_proto.h` byte-for-byte.

pub const SIMML_MAGIC: u32 = 0x4C4D_4B44; // "DKML"
pub const SIMML_PROTO_VERSION: u16 = 1;
pub const SIMML_MAX_PAYLOAD_LEN: u32 = 64 * 1024 * 1024;
pub const SIMML_MAX_TENSORS: usize = 16;
pub const SIMML_HEADER_SIZE: usize = 24;
pub const SIMML_TENSOR_DESC_SIZE: usize = 64;

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimmlOp {
    Ping = 1,
    ArenaRegister = 2,
    ArenaUnregister = 3,
    ModelLoad = 4,
    ModelUnload = 5,
    Infer = 6,
    LlmGenerate = 7,
}

impl SimmlOp {
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            1 => Some(Self::Ping),
            2 => Some(Self::ArenaRegister),
            3 => Some(Self::ArenaUnregister),
            4 => Some(Self::ModelLoad),
            5 => Some(Self::ModelUnload),
            6 => Some(Self::Infer),
            7 => Some(Self::LlmGenerate),
            _ => None,
        }
    }
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimmlStatus {
    Ok = 0,
    ErrUnsupported = -1,
    ErrInvalidArg = -2,
    ErrNotFound = -3,
    ErrIo = -4,
    ErrModelNotReady = -5,
    ErrGrammarRejected = -6,
}

impl SimmlStatus {
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => Self::Ok,
            -1 => Self::ErrUnsupported,
            -2 => Self::ErrInvalidArg,
            -3 => Self::ErrNotFound,
            -4 => Self::ErrIo,
            -5 => Self::ErrModelNotReady,
            -6 => Self::ErrGrammarRejected,
            _ => Self::ErrIo,
        }
    }
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimmlBufKind {
    Arena = 1,
    ScmFd = 2,
    Inline = 3,
}

impl SimmlBufKind {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::Arena),
            2 => Some(Self::ScmFd),
            3 => Some(Self::Inline),
            _ => None,
        }
    }
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimmlDType {
    Fp32 = 1,
    Fp16 = 2,
    Int32 = 3,
    Int64 = 4,
    Uint8 = 5,
    Bgra8IoSurface = 6,
}

impl SimmlDType {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::Fp32),
            2 => Some(Self::Fp16),
            3 => Some(Self::Int32),
            4 => Some(Self::Int64),
            5 => Some(Self::Uint8),
            6 => Some(Self::Bgra8IoSurface),
            _ => None,
        }
    }

    pub fn elem_bytes(self) -> usize {
        match self {
            Self::Fp32 | Self::Int32 => 4,
            Self::Fp16 => 2,
            Self::Int64 => 8,
            Self::Uint8 | Self::Bgra8IoSurface => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimmlHeader {
    pub magic: u32,
    pub version: u16,
    pub op: u16,
    pub seq: u64,
    pub payload_len: u32,
    pub status: i32,
}

impl SimmlHeader {
    pub fn encode(&self) -> [u8; SIMML_HEADER_SIZE] {
        let mut out = [0u8; SIMML_HEADER_SIZE];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.op.to_le_bytes());
        out[8..16].copy_from_slice(&self.seq.to_le_bytes());
        out[16..20].copy_from_slice(&self.payload_len.to_le_bytes());
        out[20..24].copy_from_slice(&self.status.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < SIMML_HEADER_SIZE {
            return None;
        }
        let h = Self {
            magic: u32::from_le_bytes(b[0..4].try_into().ok()?),
            version: u16::from_le_bytes(b[4..6].try_into().ok()?),
            op: u16::from_le_bytes(b[6..8].try_into().ok()?),
            seq: u64::from_le_bytes(b[8..16].try_into().ok()?),
            payload_len: u32::from_le_bytes(b[16..20].try_into().ok()?),
            status: i32::from_le_bytes(b[20..24].try_into().ok()?),
        };
        if h.magic != SIMML_MAGIC || h.version != SIMML_PROTO_VERSION || h.payload_len > SIMML_MAX_PAYLOAD_LEN {
            return None;
        }
        Some(h)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimmlPingResp {
    pub backend_id: u32,
    pub caps_mask: u32,
    pub max_arena_bytes: u64,
    pub proto_flags: u64,
}

impl SimmlPingResp {
    pub fn encode(&self) -> [u8; 24] {
        let mut out = [0u8; 24];
        out[0..4].copy_from_slice(&self.backend_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.caps_mask.to_le_bytes());
        out[8..16].copy_from_slice(&self.max_arena_bytes.to_le_bytes());
        out[16..24].copy_from_slice(&self.proto_flags.to_le_bytes());
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimmlArenaRegReq {
    pub arena_id: u32,
    pub flags: u32,
    pub fd_offset: u64,
    pub byte_len: u64,
}

impl SimmlArenaRegReq {
    pub fn encode(&self) -> [u8; 24] {
        let mut out = [0u8; 24];
        out[0..4].copy_from_slice(&self.arena_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.fd_offset.to_le_bytes());
        out[16..24].copy_from_slice(&self.byte_len.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < 24 {
            return None;
        }
        Some(Self {
            arena_id: u32::from_le_bytes(b[0..4].try_into().ok()?),
            flags: u32::from_le_bytes(b[4..8].try_into().ok()?),
            fd_offset: u64::from_le_bytes(b[8..16].try_into().ok()?),
            byte_len: u64::from_le_bytes(b[16..24].try_into().ok()?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimmlModelLoadResp {
    pub model_id: u32,
    pub backend_id: u32,
    pub input_count: u32,
    pub output_count: u32,
}

impl SimmlModelLoadResp {
    pub fn encode(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.model_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.backend_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.input_count.to_le_bytes());
        out[12..16].copy_from_slice(&self.output_count.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < 16 {
            return None;
        }
        Some(Self {
            model_id: u32::from_le_bytes(b[0..4].try_into().ok()?),
            backend_id: u32::from_le_bytes(b[4..8].try_into().ok()?),
            input_count: u32::from_le_bytes(b[8..12].try_into().ok()?),
            output_count: u32::from_le_bytes(b[12..16].try_into().ok()?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimmlTensorDesc {
    pub kind: u32,
    pub dtype: u32,
    pub arena_id: u32,
    pub ndim: u32,
    pub offset: u64,
    pub byte_len: u64,
    pub shape: [u32; 4],
    pub strides: [u32; 4],
}

impl SimmlTensorDesc {
    pub fn encode(&self) -> [u8; SIMML_TENSOR_DESC_SIZE] {
        let mut out = [0u8; SIMML_TENSOR_DESC_SIZE];
        out[0..4].copy_from_slice(&self.kind.to_le_bytes());
        out[4..8].copy_from_slice(&self.dtype.to_le_bytes());
        out[8..12].copy_from_slice(&self.arena_id.to_le_bytes());
        out[12..16].copy_from_slice(&self.ndim.to_le_bytes());
        out[16..24].copy_from_slice(&self.offset.to_le_bytes());
        out[24..32].copy_from_slice(&self.byte_len.to_le_bytes());
        for i in 0..4 {
            out[32 + i * 4..36 + i * 4].copy_from_slice(&self.shape[i].to_le_bytes());
            out[48 + i * 4..52 + i * 4].copy_from_slice(&self.strides[i].to_le_bytes());
        }
        out
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < SIMML_TENSOR_DESC_SIZE {
            return None;
        }
        let mut shape = [0u32; 4];
        let mut strides = [0u32; 4];
        for i in 0..4 {
            shape[i] = u32::from_le_bytes(b[32 + i * 4..36 + i * 4].try_into().ok()?);
            strides[i] = u32::from_le_bytes(b[48 + i * 4..52 + i * 4].try_into().ok()?);
        }
        Some(Self {
            kind: u32::from_le_bytes(b[0..4].try_into().ok()?),
            dtype: u32::from_le_bytes(b[4..8].try_into().ok()?),
            arena_id: u32::from_le_bytes(b[8..12].try_into().ok()?),
            ndim: u32::from_le_bytes(b[12..16].try_into().ok()?),
            offset: u64::from_le_bytes(b[16..24].try_into().ok()?),
            byte_len: u64::from_le_bytes(b[24..32].try_into().ok()?),
            shape,
            strides,
        })
    }

    pub fn shape_vec(&self) -> Vec<usize> {
        let n = (self.ndim as usize).min(4);
        self.shape[..n].iter().map(|&d| d as usize).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimmlInferReqHeader {
    pub model_id: u32,
    pub num_inputs: u32,
    pub num_outputs: u32,
    pub flags: u32,
}

impl SimmlInferReqHeader {
    pub fn encode(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.model_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.num_inputs.to_le_bytes());
        out[8..12].copy_from_slice(&self.num_outputs.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < 16 {
            return None;
        }
        Some(Self {
            model_id: u32::from_le_bytes(b[0..4].try_into().ok()?),
            num_inputs: u32::from_le_bytes(b[4..8].try_into().ok()?),
            num_outputs: u32::from_le_bytes(b[8..12].try_into().ok()?),
            flags: u32::from_le_bytes(b[12..16].try_into().ok()?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimmlInferRespHeader {
    pub exec_ns: u64,
    pub backend_id: u32,
    pub inline_bytes: u32,
}

impl SimmlInferRespHeader {
    pub fn encode(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&self.exec_ns.to_le_bytes());
        out[8..12].copy_from_slice(&self.backend_id.to_le_bytes());
        out[12..16].copy_from_slice(&self.inline_bytes.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < 16 {
            return None;
        }
        Some(Self {
            exec_ns: u64::from_le_bytes(b[0..8].try_into().ok()?),
            backend_id: u32::from_le_bytes(b[8..12].try_into().ok()?),
            inline_bytes: u32::from_le_bytes(b[12..16].try_into().ok()?),
        })
    }
}

pub fn encode_model_load_req(flags: u32, spec: &str) -> Vec<u8> {
    let bytes = spec.as_bytes();
    let mut out = Vec::with_capacity(16 + bytes.len());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

pub fn decode_model_load_req(b: &[u8]) -> Option<(u32, String)> {
    if b.len() < 16 {
        return None;
    }
    let flags = u32::from_le_bytes(b[0..4].try_into().ok()?);
    let len = u32::from_le_bytes(b[4..8].try_into().ok()?) as usize;
    if 16usize.checked_add(len)? > b.len() {
        return None;
    }
    let spec = std::str::from_utf8(&b[16..16 + len]).ok()?.to_string();
    Some((flags, spec))
}
