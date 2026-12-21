//! Per-session call profiling state for Zsh's `zsh/zprof` module.

use std::collections::BTreeMap;

use osh_core::SmallBytes;

/// Converts an `(secs, nanos)` tuple from `OsWorld::monotonic_now()` into nanoseconds.
#[inline]
#[must_use]
pub fn monotonic_to_ns((secs, nanos): (i64, u32)) -> u64 {
    u64::try_from(secs)
        .unwrap_or(0)
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(nanos))
}

/// Accumulated timing and invocation counts for one profiled shell function.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZprofFuncStats {
    pub calls: u64,
    pub total_ns: u64,
    pub self_ns: u64,
    pub active: u32,
}

/// Accumulated timing and invocation counts for one `(caller, callee)` call-graph edge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZprofArcStats {
    pub calls: u64,
    pub total_ns: u64,
    pub self_ns: u64,
    pub active: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ZprofFrame {
    name: SmallBytes,
    caller: Option<SmallBytes>,
    start_ns: u64,
    child_ns: u64,
}

/// Active call stack and cumulative function/arc statistics for `zsh/zprof`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZprofState {
    pub funcs: BTreeMap<SmallBytes, ZprofFuncStats>,
    pub arcs: BTreeMap<(SmallBytes, SmallBytes), ZprofArcStats>,
    stack: Vec<ZprofFrame>,
}

impl ZprofState {
    /// Records entry into `name` at monotonic timestamp `now_ns`.
    pub fn enter(&mut self, name: SmallBytes, now_ns: u64) {
        let caller = self.stack.last().map(|f| f.name.clone());
        let fn_stats = self.funcs.entry(name.clone()).or_default();
        fn_stats.calls = fn_stats.calls.saturating_add(1);
        fn_stats.active = fn_stats.active.saturating_add(1);

        if let Some(ref caller_name) = caller {
            let arc = self
                .arcs
                .entry((caller_name.clone(), name.clone()))
                .or_default();
            arc.calls = arc.calls.saturating_add(1);
            arc.active = arc.active.saturating_add(1);
        }

        self.stack.push(ZprofFrame {
            name,
            caller,
            start_ns: now_ns,
            child_ns: 0,
        });
    }

    /// Records exit from the innermost active profiled frame at monotonic timestamp `now_ns`.
    ///
    /// Becomes a safe no-op if the stack is empty (for example after `zprof -c` or module
    /// unload/reload inside an active function).
    pub fn exit(&mut self, now_ns: u64) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        let elapsed = now_ns.saturating_sub(frame.start_ns);
        let self_time = elapsed.saturating_sub(frame.child_ns);

        if let Some(fn_stats) = self.funcs.get_mut(&frame.name) {
            fn_stats.active = fn_stats.active.saturating_sub(1);
            fn_stats.self_ns = fn_stats.self_ns.saturating_add(self_time);
            if fn_stats.active == 0 {
                fn_stats.total_ns = fn_stats.total_ns.saturating_add(elapsed);
            }
        }

        if let Some(ref caller) = frame.caller
            && let Some(arc) = self.arcs.get_mut(&(caller.clone(), frame.name))
        {
            arc.active = arc.active.saturating_sub(1);
            arc.self_ns = arc.self_ns.saturating_add(self_time);
            if arc.active == 0 {
                arc.total_ns = arc.total_ns.saturating_add(elapsed);
            }
        }

        if let Some(parent) = self.stack.last_mut() {
            parent.child_ns = parent.child_ns.saturating_add(elapsed);
        }
    }

    /// Clears all recorded function stats, call-graph edges, and active frames.
    pub fn reset(&mut self) {
        self.funcs.clear();
        self.arcs.clear();
        self.stack.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb(s: &str) -> SmallBytes {
        SmallBytes::from(s)
    }

    #[test]
    fn monotonic_to_ns_handles_normal_and_negative_secs() {
        assert_eq!(monotonic_to_ns((2, 500)), 2_000_000_500);
        assert_eq!(monotonic_to_ns((-1, 250)), 250);
    }

    #[test]
    fn nested_calls_track_self_total_and_arcs() {
        let mut zp = ZprofState::default();
        zp.enter(sb("outer"), 100);
        zp.enter(sb("inner"), 120);
        zp.exit(170); // inner: 50
        zp.enter(sb("inner"), 180);
        zp.exit(210); // inner: 30
        zp.exit(250); // outer: 150 total, 70 self

        let outer = &zp.funcs[&sb("outer")];
        assert_eq!(
            (outer.calls, outer.total_ns, outer.self_ns, outer.active),
            (1, 150, 70, 0)
        );
        let inner = &zp.funcs[&sb("inner")];
        assert_eq!(
            (inner.calls, inner.total_ns, inner.self_ns, inner.active),
            (2, 80, 80, 0)
        );
        let arc = &zp.arcs[&(sb("outer"), sb("inner"))];
        assert_eq!(
            (arc.calls, arc.total_ns, arc.self_ns, arc.active),
            (2, 80, 80, 0)
        );
    }

    #[test]
    fn direct_recursion_avoids_total_double_counting() {
        let mut zp = ZprofState::default();
        zp.enter(sb("rec"), 0);
        zp.enter(sb("rec"), 10);
        zp.enter(sb("rec"), 20);
        zp.enter(sb("rec"), 30);
        zp.exit(40); // elapsed 10, self 10
        zp.exit(50); // elapsed 30, self 20
        zp.exit(60); // elapsed 50, self 20
        zp.exit(70); // elapsed 70, self 20

        let rec = &zp.funcs[&sb("rec")];
        assert_eq!(
            (rec.calls, rec.total_ns, rec.self_ns, rec.active),
            (4, 70, 70, 0)
        );
        let self_arc = &zp.arcs[&(sb("rec"), sb("rec"))];
        assert_eq!(
            (
                self_arc.calls,
                self_arc.total_ns,
                self_arc.self_ns,
                self_arc.active
            ),
            (3, 50, 50, 0)
        );
    }

    #[test]
    fn mutual_recursion_tracks_both_functions_and_arcs() {
        let mut zp = ZprofState::default();
        zp.enter(sb("a"), 0);
        zp.enter(sb("b"), 10);
        zp.enter(sb("a"), 20);
        zp.exit(30); // inner a: 10
        zp.exit(50); // b: 40 total, 30 self
        zp.exit(70); // outer a: 70 total, 30 self

        let a = &zp.funcs[&sb("a")];
        assert_eq!((a.calls, a.total_ns, a.self_ns, a.active), (2, 70, 40, 0));
        let b = &zp.funcs[&sb("b")];
        assert_eq!((b.calls, b.total_ns, b.self_ns, b.active), (1, 40, 30, 0));
        let ab = &zp.arcs[&(sb("a"), sb("b"))];
        assert_eq!(
            (ab.calls, ab.total_ns, ab.self_ns, ab.active),
            (1, 40, 30, 0)
        );
        let ba = &zp.arcs[&(sb("b"), sb("a"))];
        assert_eq!(
            (ba.calls, ba.total_ns, ba.self_ns, ba.active),
            (1, 10, 10, 0)
        );
    }

    #[test]
    fn reset_and_empty_exit_are_safe() {
        let mut zp = ZprofState::default();
        zp.exit(10);
        zp.enter(sb("f"), 20);
        zp.reset();
        assert!(zp.funcs.is_empty());
        assert!(zp.arcs.is_empty());
        zp.exit(30);
        assert!(zp.funcs.is_empty());
    }
}
