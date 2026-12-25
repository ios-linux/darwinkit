//! Windows stub for the Linux Unix-socket/memfd surface broker (`conn/surface.rs`).
//!
//! Cross-process `SCM_RIGHTS` / `memfd` surface sharing is unavailable across the WSL2 <-> Windows
//! Hyper-V vmbus bridge, so Windows `mtlvk.exe` advertises `caps = 0` in `HELLO` and `metalhostd`
//! uses standard copied buffers (`VKMTL_BUF_WRITE` / `VKMTL_BUF_READ`) for every shared buffer and
//! buffer-backed IOSurface texture.

use super::*;
use std::sync::atomic::AtomicU64;

pub(super) struct BrokerPlane {
    pub(super) key: (u64, u64),
    pub(super) buffer: Buffer,
    pub(super) pitch: u64,
    pub(super) alpha_state: AtomicU64,
}

#[allow(dead_code)]
pub(super) struct BrokerCpuReadGuard<'a>(std::marker::PhantomData<&'a BrokerPlane>);
#[allow(dead_code)]
pub(super) struct BrokerCpuWriteGuard<'a>(std::marker::PhantomData<&'a BrokerPlane>);

impl BrokerPlane {
    pub(super) fn inc_in_flight_gpu_ops(&self) {}

    pub(super) fn dec_in_flight_gpu_ops(&self) {}

    pub(super) fn has_in_flight_gpu_ops(&self) -> bool {
        false
    }

    pub(super) fn try_begin_cpu_read(&self) -> Option<BrokerCpuReadGuard<'_>> {
        None
    }

    pub(super) fn try_begin_cpu_write(&self) -> Option<BrokerCpuWriteGuard<'_>> {
        None
    }

    #[allow(dead_code)]
    pub(super) fn lookup(_key: (u64, u64)) -> Option<Arc<Self>> {
        None
    }

    pub(super) fn root_descriptor(&self) -> &TextureDescriptor {
        unreachable!("BrokerPlane is never constructed on Windows")
    }

    pub(super) fn view_source(&self, _desc: TextureDescriptor, _pitch: u64) -> Option<&Texture> {
        None
    }

    pub(super) fn cached_derived_view(&self, _desc: TextureDescriptor) -> Res<Option<Texture>> {
        Ok(None)
    }
}

#[cfg_attr(not(feature = "surface-diag"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LayoutMissKind {
    Decode,
    NoLayout,
    DriverPitch,
    PitchMismatch { larger: bool, align256: bool },
    LogicalUnder,
    LogicalTail,
    Mapped,
}

#[derive(Debug)]
pub(super) struct LayoutQueryError {
    #[cfg_attr(not(feature = "surface-diag"), allow(dead_code))]
    pub(super) kind: LayoutMissKind,
    pub(super) message: String,
}

impl LayoutQueryError {
    pub(super) fn new(kind: LayoutMissKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Debug)]
pub(super) struct SurfaceLayout {
    pub(super) pitch: u32,
    pub(super) logical: u64,
    pub(super) mapped: u64,
}

impl State {
    pub(super) fn query_surface_layout(
        &self,
        _payload: &[u8],
    ) -> Result<SurfaceLayout, LayoutQueryError> {
        Err(LayoutQueryError::new(
            LayoutMissKind::NoLayout,
            "surface broker unavailable on Windows host backend",
        ))
    }

    pub(super) fn bind_surface(
        &mut self,
        _payload: &[u8],
        _fd: Option<OwnedFd>,
    ) -> Res<(u64, u32)> {
        Err("surface broker unavailable on Windows host backend".into())
    }
}
