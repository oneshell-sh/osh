//! Bounded direct-mapped in-memory cache for small `< 2048 B` `eval` strings.
//!
//! Shared across Zsh (`eval_batch`) and Bash/POSIX (`eval_incremental_with_origin`).
//! Entries are keyed by dialect, parse-time syntax options, alias and disabled-reserved-word
//! fingerprints, `force_comments`, `text_line_base`, `eval_lineno`, and exact source bytes.

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, SmallBytes, SyntaxOptions};
use osh_state::{OptId, ShellState};
use osh_sys::OsWorld;
use osh_vm::bytecode::codec::CachedEntry;
use osh_vm::bytecode::{BytecodeChunk, Op};
use osh_vm::{EvalHost, ShellVm, VmError, fast_hash64};

use crate::bc_cache::MIN_CACHE_SOURCE_LEN;

/// Number of direct-mapped slots (power of two).
const SMALL_EVAL_SLOTS: usize = 128;

/// Cache key capturing every parse-time input that can affect compiled HIR/bytecode.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct SmallEvalKey {
    pub(crate) dialect: DialectId,
    pub(crate) policy_key: u64,
    pub(crate) syntax_opts: SyntaxOptions,
    pub(crate) alias_fp: u64,
    pub(crate) disabled_reswords_fp: u64,
    pub(crate) force_comments: bool,
    pub(crate) eval_lineno: bool,
    pub(crate) text_line_base: u32,
    pub(crate) content_hash: u64,
}

impl SmallEvalKey {
    #[allow(
        clippy::too_many_arguments,
        reason = "small eval cache key captures every parse-time context field"
    )]
    #[must_use]
    pub(crate) fn new(
        state: &ShellState,
        syntax_opts: SyntaxOptions,
        alias_fp: u64,
        disabled_reswords_fp: u64,
        force_comments: bool,
        source: &[u8],
    ) -> Self {
        Self {
            dialect: state.core.options.dialect,
            policy_key: state.core.options.eval_policy().policy_key(),
            syntax_opts,
            alias_fp,
            disabled_reswords_fp,
            force_comments,
            eval_lineno: state.core.options.get(OptId::EvalLineno),
            text_line_base: state.core.text_line_base,
            content_hash: fast_hash64(source),
        }
    }

    #[inline]
    fn slot(self) -> usize {
        (self.content_hash as usize) & (SMALL_EVAL_SLOTS - 1)
    }
}

#[derive(Clone, Debug)]
struct SmallEvalEntry {
    key: SmallEvalKey,
    source: SmallBytes,
    chunks: Arc<[Arc<BytecodeChunk>]>,
}

/// Fixed-capacity direct-mapped cache allocated lazily on the first `insert`.
#[derive(Default, Debug)]
pub(crate) struct SmallEvalCache {
    slots: Vec<Option<SmallEvalEntry>>,
}

impl SmallEvalCache {
    /// Returns `true` when `source` is eligible for the small in-memory `eval` cache.
    #[inline]
    #[must_use]
    pub(crate) fn is_eligible(state: &ShellState, source: &[u8]) -> bool {
        !source.is_empty()
            && source.len() < MIN_CACHE_SOURCE_LEN
            && !state.core.options.no_exec()
            && !state.core.interactive
    }

    /// Builds a [`SmallEvalKey`] from `state` and `host`, returning `None` when ineligible.
    pub(crate) fn key_for(
        host: &mut crate::session_host::SessionHost,
        state: &ShellState,
        force_comments: bool,
        source: &[u8],
    ) -> Option<SmallEvalKey> {
        if !Self::is_eligible(state, source) {
            return None;
        }
        let mut syntax_opts = state.syntax_view();
        if force_comments {
            syntax_opts.interactive_comments = true;
        }
        Some(SmallEvalKey::new(
            state,
            syntax_opts,
            host.current_alias_content_fp(state),
            crate::bc_cache::disabled_reswords_fp(&state.core.disabled_reswords),
            force_comments,
            source,
        ))
    }

    #[inline]
    #[must_use]
    pub(crate) fn get(
        &self,
        key: SmallEvalKey,
        source: &[u8],
    ) -> Option<Arc<[Arc<BytecodeChunk>]>> {
        let entry = self.slots.get(key.slot())?.as_ref()?;
        (entry.key == key && entry.source.as_bytes() == source).then(|| Arc::clone(&entry.chunks))
    }

    pub(crate) fn insert(
        &mut self,
        key: SmallEvalKey,
        source: &[u8],
        chunks: Arc<[Arc<BytecodeChunk>]>,
    ) {
        if self.slots.is_empty() {
            self.slots.resize_with(SMALL_EVAL_SLOTS, || None);
        }
        self.slots[key.slot()] = Some(SmallEvalEntry {
            key,
            source: SmallBytes::from_slice(source),
            chunks,
        });
    }
}

#[inline]
pub(crate) fn chunk_is_noop(chunk: &BytecodeChunk) -> bool {
    chunk
        .ops
        .iter()
        .all(|o| matches!(o, Op::Nop | Op::ReturnFrame))
}

pub(crate) fn exec_batch_items<T>(
    vm: &mut ShellVm,
    state: &mut ShellState,
    items: Vec<T>,
    is_noop: impl Fn(&T) -> bool,
    mut run_one: impl FnMut(&mut ShellVm, &mut ShellState, T) -> Result<ExitStatus, VmError>,
) -> Result<ExitStatus, VmError> {
    let allow_tail = vm.tail_exit_eligible;
    let last_exec = allow_tail
        .then(|| items.iter().rposition(|it| !is_noop(it)))
        .flatten();
    let mut res = Ok(state.core.last_status);
    for (idx, item) in items.into_iter().enumerate() {
        vm.tail_exit_eligible = allow_tail && last_exec == Some(idx);
        res = run_one(vm, state, item);
        match res {
            Ok(st) => state.core.last_status = st,
            Err(_) => break,
        }
    }
    vm.tail_exit_eligible = allow_tail;
    res
}

pub(crate) fn exec_cached_chunks<W: OsWorld>(
    host: &mut dyn EvalHost<W>,
    state: &mut ShellState,
    world: &mut W,
    vm: &mut ShellVm,
    builtins: &mut BuiltinRegistry,
    chunks: &[Arc<BytecodeChunk>],
    track_eval_lineno: bool,
) -> Result<ExitStatus, VmError> {
    let allow_tail = vm.tail_exit_eligible;
    let last_exec = allow_tail
        .then(|| chunks.iter().rposition(|c| !chunk_is_noop(c)))
        .flatten();
    let mut res = Ok(state.core.last_status);
    for (idx, chunk) in chunks.iter().enumerate() {
        vm.tail_exit_eligible = allow_tail && last_exec == Some(idx);
        if track_eval_lineno
            && !state.core.options.get(OptId::EvalLineno)
            && let Some(&line) = chunk.pc_lines.first()
            && line > 0
        {
            state.core.current_lineno = line;
        }
        res = vm.exec_chunk(state, world, builtins, host, Arc::clone(chunk));
        match res {
            Ok(st) => state.core.last_status = st,
            Err(_) => break,
        }
    }
    vm.tail_exit_eligible = allow_tail;
    res
}

pub(crate) fn cached_entry_start_line(source: &[u8], entry: &CachedEntry) -> Option<u32> {
    if let CachedEntry::Chunk(c) = entry
        && let Some(&ln) = c.chunk.pc_lines.first()
        && ln > 0
    {
        return Some(ln);
    }
    let pos = (entry.start_byte() as usize).min(source.len());
    let ws = source[pos..]
        .iter()
        .take_while(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .count();
    Some(1 + source[..pos + ws].iter().filter(|&&b| b == b'\n').count() as u32)
}

/// Bash and POSIX shells go on with the next command after an error that was already reported,
/// except in a subshell.
pub(crate) fn resume_after_discard(
    state: &ShellState,
    result: Result<ExitStatus, VmError>,
) -> Result<ExitStatus, VmError> {
    match result {
        Err(VmError::Aborted(status)) if state.core.options.dialect.caps().posix_bash_compat => {
            if state.core.subshell_depth > 0 {
                Err(VmError::Exit(status))
            } else {
                Ok(status)
            }
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use osh_core::DialectId;
    use osh_state::ShellState;
    use osh_sys::MockWorld;

    use crate::ShellSession;

    #[test]
    fn small_eval_cache_hits_and_invalidates_on_alias_and_option_changes() {
        let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
        assert_eq!(sess.eval_command_string(b"eval 'print one'").0, 0);
        assert_eq!(sess.eval_command_string(b"eval 'print one'").0, 0);
        // Define an alias that changes how the same eval text parses.
        assert_eq!(sess.eval_command_string(b"alias greet='print old'").0, 0);
        assert_eq!(sess.eval_command_string(b"eval 'greet'").0, 0);
        assert_eq!(sess.eval_command_string(b"alias greet='print new'").0, 0);
        assert_eq!(sess.eval_command_string(b"eval 'greet'").0, 0);
        assert_eq!(sess.world.stdout_bytes(), b"one\none\nold\nnew\n");

        // Changing a syntax option invalidates the cached parse.
        let mut sess2 = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
        assert_eq!(
            sess2
                .eval_command_string(b"setopt ignorebraces; eval 'print {a,b}'")
                .0,
            0
        );
        assert_eq!(
            sess2
                .eval_command_string(b"unsetopt ignorebraces; eval 'print {a,b}'")
                .0,
            0
        );
        assert_eq!(sess2.world.stdout_bytes(), b"{a,b}\na b\n");

        // Changing EVAL_LINENO produces a distinct key.
        let mut st_off = ShellState::new(DialectId::Zsh, false);
        let mut st_on = ShellState::new(DialectId::Zsh, false);
        st_off.set_zsh_option("eval_lineno", false).unwrap();
        st_on.set_zsh_option("eval_lineno", true).unwrap();
        let k_off =
            super::SmallEvalKey::new(&st_off, st_off.syntax_view(), 0, 0, false, b"echo $LINENO");
        let k_on =
            super::SmallEvalKey::new(&st_on, st_on.syntax_view(), 0, 0, false, b"echo $LINENO");
        assert_ne!(k_off, k_on);

        // Changing ShellProfile or EvalPolicy flags produces a distinct key.
        let mut st_sh = ShellState::new(DialectId::Posix, false);
        let mut st_dash = ShellState::new(DialectId::Posix, false);
        st_sh.core.options.profile = osh_core::ShellProfile::PosixSh;
        st_dash.core.options.profile = osh_core::ShellProfile::Dash;
        let k_sh =
            super::SmallEvalKey::new(&st_sh, st_sh.syntax_view(), 0, 0, false, b"echo a\\nb");
        let k_dash =
            super::SmallEvalKey::new(&st_dash, st_dash.syntax_view(), 0, 0, false, b"echo a\\nb");
        assert_ne!(k_sh, k_dash);
    }

    #[test]
    fn bash_multi_unit_eval_is_not_miscached_across_alias_mutation() {
        let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Bash, false);
        let code = b"shopt -s expand_aliases\n\
                     eval $'alias x=\"echo first\"\\nx'\n\
                     alias x='echo second'\n\
                     eval $'alias x=\"echo first\"\\nx'\n";
        assert_eq!(sess.eval_source(code).0, 0);
        assert_eq!(sess.world.stdout_bytes(), b"first\nfirst\n");

        // Single-unit eval in Bash caches and still invalidates on alias change.
        let mut sess2 = ShellSession::new_fast(MockWorld::new(), DialectId::Bash, false);
        let code2 = b"shopt -s expand_aliases\n\
                      alias g='echo alpha'\n\
                      eval 'g'\n\
                      eval 'g'\n\
                      alias g='echo beta'\n\
                      eval 'g'\n";
        assert_eq!(sess2.eval_source(code2).0, 0);
        assert_eq!(sess2.world.stdout_bytes(), b"alpha\nalpha\nbeta\n");
    }

    #[test]
    fn bash_command_string_hits_small_eval_cache_and_invalidates() {
        let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Bash, false);
        assert_eq!(sess.eval_command_string(b"echo hi").0, 0);
        assert_eq!(sess.eval_command_string(b"echo hi").0, 0);

        // Cache slot for `b"echo hi"` must be populated after the first CommandString turn.
        let key = super::SmallEvalCache::key_for(&mut sess.host, &sess.state, false, b"echo hi")
            .expect("eligible key");
        assert!(sess.host.small_eval_cache.get(key, b"echo hi").is_some());

        // Alias change produces a distinct key and evaluates the new command.
        assert_eq!(
            sess.eval_command_string(b"shopt -s expand_aliases; alias greet='echo one'")
                .0,
            0
        );
        assert_eq!(sess.eval_command_string(b"greet").0, 0);
        assert_eq!(sess.eval_command_string(b"greet").0, 0);
        let key_old = super::SmallEvalCache::key_for(&mut sess.host, &sess.state, false, b"greet")
            .expect("old alias key");
        assert!(sess.host.small_eval_cache.get(key_old, b"greet").is_some());

        assert_eq!(sess.eval_command_string(b"alias greet='echo two'").0, 0);
        let key_new = super::SmallEvalCache::key_for(&mut sess.host, &sess.state, false, b"greet")
            .expect("new alias key");
        assert_ne!(key_old, key_new);
        assert_eq!(sess.eval_command_string(b"greet").0, 0);

        // Option/shopt change invalidates the cached parse.
        assert_eq!(sess.eval_command_string(b"shopt -s nocasematch").0, 0);
        let key_opt =
            super::SmallEvalCache::key_for(&mut sess.host, &sess.state, false, b"echo hi")
                .expect("opt key");
        assert_ne!(key, key_opt);

        // History expansion enabled on Bash CommandString still never reads/writes stale entries
        // when `eval_incremental_with_origin` runs with `ParseOrigin::Eval` at depth 0.
        let mut sess_h = ShellSession::new_fast(MockWorld::new(), DialectId::Bash, false);
        assert_eq!(sess_h.eval_command_string(b"set -o history; set -H").0, 0);
        assert_eq!(sess_h.eval_source(b"echo hist_guard").0, 0);
        let key_h = super::SmallEvalCache::key_for(
            &mut sess_h.host,
            &sess_h.state,
            false,
            b"echo hist_guard",
        )
        .expect("hist key");
        assert!(
            sess_h
                .host
                .small_eval_cache
                .get(key_h, b"echo hist_guard")
                .is_none()
        );

        assert_eq!(sess.world.stdout_bytes(), b"hi\nhi\none\none\ntwo\n");
    }
}
