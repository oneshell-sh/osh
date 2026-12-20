//! Zero-overhead optional observer hooks for `CodeArena` lifecycle trace conformance.

use std::sync::Arc;

/// Observable lifecycle event emitted by [`super::CodeArena`] matching
/// `docs/tla/JitCodeArenaLifecycle.tla`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ArenaTraceEvent {
    AllocChunk { chunk_id: u32, len: usize },
    SealStubPage { chunk_id: u32 },
    BeginPatchTail { chunk_id: u32 },
    FinishPatchTail { chunk_id: u32 },
    EnterFrame { chunk_id: u32 },
    ExitFrame { chunk_id: u32 },
    BeginFlush { chunk_id: u32 },
    UnmapChunk { chunk_id: u32, len: usize },
}

/// Callback invoked synchronously on each [`ArenaTraceEvent`] when trace recording is enabled.
pub type ArenaObserver = Arc<dyn Fn(ArenaTraceEvent) + Send + Sync>;

#[inline]
pub(super) fn emit(obs: &Option<ArenaObserver>, event: ArenaTraceEvent) {
    if let Some(cb) = obs {
        cb(event);
    }
}

pub(super) struct FrameTraceGuard<'a> {
    obs: &'a Option<ArenaObserver>,
    chunk_id: u32,
}

impl<'a> FrameTraceGuard<'a> {
    #[inline]
    pub(super) fn enter(obs: &'a Option<ArenaObserver>, chunk_id: u32) -> Self {
        emit(obs, ArenaTraceEvent::EnterFrame { chunk_id });
        Self { obs, chunk_id }
    }
}

impl Drop for FrameTraceGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        emit(
            self.obs,
            ArenaTraceEvent::ExitFrame {
                chunk_id: self.chunk_id,
            },
        );
    }
}
