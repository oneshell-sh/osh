//! RAII terminal raw-mode guard with retry-on-drop and optional trace observer hooks.

use osh_core::{Fd, SmallBytes};
use osh_sys::{OsWorld, SavedTermios};

use crate::trace::{ZleObserver, ZleTraceEvent, emit};

/// RAII guard restoring terminal attributes on every exit path (normal return, EOF,
/// `Ctrl-C`, error, or unwind).
pub(crate) struct RawModeGuard<'w, W: OsWorld> {
    world: &'w mut W,
    fd: Fd,
    saved: Option<SavedTermios>,
    paste_disable: Option<(Fd, SmallBytes)>,
    pub(crate) observer: Option<ZleObserver>,
}

impl<'w, W: OsWorld> RawModeGuard<'w, W> {
    pub(crate) fn enter(world: &'w mut W, fd: Fd, observer: Option<ZleObserver>) -> Self {
        let saved = if world.isatty(fd) {
            world.raw_mode_enter(fd).ok()
        } else {
            None
        };
        if saved.is_some() {
            emit(&observer, ZleTraceEvent::RawModeEnter { raw_saved: true });
        }
        Self {
            world,
            fd,
            saved,
            paste_disable: None,
            observer,
        }
    }

    pub(crate) fn enable_bracketed_paste(&mut self, out_fd: Fd, start: &[u8], end: SmallBytes) {
        if !start.is_empty() {
            crate::render::write_all_fd(self.world, out_fd, start);
        }
        if !end.is_empty() {
            self.paste_disable = Some((out_fd, end));
        }
    }

    fn disable_bracketed_paste(&mut self) {
        if let Some((fd, end)) = self.paste_disable.take() {
            crate::render::write_all_fd(self.world, fd, end.as_bytes());
        }
    }

    pub(crate) fn restore_now(&mut self) {
        self.disable_bracketed_paste();
        if let Some(saved) = self.saved.as_ref() {
            if self.world.raw_mode_restore(self.fd, saved).is_ok() {
                self.saved = None;
                emit(&self.observer, ZleTraceEvent::RawRestoreNowOk);
            } else {
                emit(&self.observer, ZleTraceEvent::RawRestoreNowFail);
            }
        }
    }

    #[inline]
    pub(crate) fn world(&self) -> &W {
        self.world
    }

    #[inline]
    pub(crate) fn world_mut(&mut self) -> &mut W {
        self.world
    }
}

impl<W: OsWorld> Drop for RawModeGuard<'_, W> {
    fn drop(&mut self) {
        self.disable_bracketed_paste();
        if let Some(saved) = self.saved.as_ref()
            && self.world.raw_mode_restore(self.fd, saved).is_ok()
        {
            self.saved = None;
        }
        emit(
            &self.observer,
            ZleTraceEvent::RawModeDrop {
                raw_saved_after: self.saved.is_some(),
            },
        );
    }
}
