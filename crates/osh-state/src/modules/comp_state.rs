//! Runtime state for Zsh programmable completion (`zsh/complete`, `zsh/computil`, `zsh/complist`).

use osh_core::SmallBytes;
use rustc_hash::FxHashMap;

use crate::bash_complete::BashCompletions;
use crate::zsh_tables::CompDefTable;

/// Sorting order applied to a completion match group (`compadd -J` / `-V` / `-o[spec]`).
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub enum CompSortOrder {
    /// Standard lexicographical sort (ignoring backslashes in match keys).
    #[default]
    Lex,
    /// Reverse lexicographical sort.
    LexRev,
    /// Natural numeric sort (`r1.2 < r1.10`).
    Numeric,
    /// Reverse natural numeric sort (`r2.34 > r2.3 > r1.10`).
    NumericRev,
    /// Preserve insertion order (`-V` or `compadd -o nosort`).
    Unsorted,
}

/// Deduplication policy for a completion group (`-1` / `-2` / default).
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub enum CompDedupMode {
    /// Deduplicate all equal matches within the group (default for `-J`).
    #[default]
    All,
    /// Deduplicate consecutive equal matches only (`-1`).
    Consecutive,
    /// Keep all duplicates (`-2`).
    None,
}

/// One completion candidate registered via `compadd`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct CompMatch {
    /// Core matched string (without `ipre`/`pre`/`suf`/`isuf`).
    pub text: SmallBytes,
    /// Ignored prefix (`-i` / `$IPREFIX`).
    pub ipre: SmallBytes,
    /// Inserted prefix (`-P`).
    pub pre: SmallBytes,
    /// Hidden prefix (`-p`).
    pub hpre: SmallBytes,
    /// Hidden suffix (`-s`).
    pub hsuf: SmallBytes,
    /// Inserted suffix (`-S`).
    pub suf: SmallBytes,
    /// True if `-S` was explicitly passed (even `-S ''`), suppressing default trailing space.
    pub explicit_suffix: bool,
    /// Ignored suffix (`-I` / `$ISUFFIX`).
    pub isuf: SmallBytes,
    /// Explicit display string from `compadd -d array`, if any.
    pub disp: Option<SmallBytes>,
    /// True if `-Q` was specified (do not shell-quote on insertion).
    pub no_quote: bool,
    /// True if `-f` was specified (treat as file for `ZLS_COLORS`).
    pub is_file: bool,
    /// Path prefix (`-W`) used to `stat` file matches for `ZLS_COLORS`.
    pub file_prefix: SmallBytes,
    /// True if `-q` (auto-remove suffix on space/separator) was specified.
    pub auto_remove_suffix: bool,
    /// True if `-n` (hidden from display list) was specified.
    pub hidden: bool,
    /// True if `-l` (list one per line) was specified.
    pub list_one_per_line: bool,
    /// True if `-o match` (sort by match string even when `-d` display exists).
    pub sort_by_match: bool,
    /// True if `-o` was explicitly given with display strings (keeps display order aligned with sort).
    pub explicit_sort: bool,
    /// Match-spec insert positions recorded during matching (1-based char offsets).
    pub insert_positions: Vec<usize>,
}

impl CompMatch {
    /// Full string used for display when `disp` is `None`.
    #[must_use]
    pub fn display_text(&self) -> SmallBytes {
        if let Some(d) = &self.disp {
            return d.clone();
        }
        let mut out = Vec::with_capacity(self.pre.len() + self.text.len());
        out.extend_from_slice(self.pre.as_bytes());
        out.extend_from_slice(self.text.as_bytes());
        SmallBytes::from(out)
    }

    /// Sort key matching Zsh `compadd`: uses `text` (or `disp` when `-d` without `-o match`).
    #[must_use]
    pub fn sort_key(&self) -> SmallBytes {
        if !self.sort_by_match
            && let Some(d) = &self.disp
        {
            return d.clone();
        }
        let mut out = Vec::with_capacity(self.pre.len() + self.text.len());
        out.extend_from_slice(self.pre.as_bytes());
        out.extend_from_slice(self.text.as_bytes());
        SmallBytes::from(out)
    }
}

/// One completion match group (`-J name` or `-V name`).
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct CompGroup {
    pub name: SmallBytes,
    pub sorted: bool,
    pub sort_order: CompSortOrder,
    pub dedup_mode: CompDedupMode,
    /// Descriptions from `-X` (rendered when the group has matches).
    pub explanations: Vec<SmallBytes>,
    /// Unconditional messages from `-x` (rendered even with zero matches).
    pub messages: Vec<SmallBytes>,
    pub matches: Vec<CompMatch>,
}

impl CompGroup {
    #[must_use]
    pub fn new(name: SmallBytes, sorted: bool) -> Self {
        Self {
            name,
            sorted,
            sort_order: if sorted {
                CompSortOrder::Lex
            } else {
                CompSortOrder::Unsorted
            },
            dedup_mode: if sorted {
                CompDedupMode::All
            } else {
                CompDedupMode::None
            },
            explanations: Vec::new(),
            messages: Vec::new(),
            matches: Vec::new(),
        }
    }
}

/// One active `comptags` / `comptry` frame pushed by `_tags`.
#[derive(Clone, Debug, Default)]
pub struct CompTagsFrame {
    /// Function call-stack nesting depth (`funcstack.len() - 1` or `- 2` for `comptags -i-`).
    pub level: usize,
    pub context: SmallBytes,
    /// All candidate tags offered to `_tags`.
    pub offered: Vec<SmallBytes>,
    /// Ordered list of tag sets added via `comptry`. Each entry is `(base_tag, full_spec)`.
    pub sets: Vec<Vec<(SmallBytes, SmallBytes)>>,
    /// Index of the current set being tried (`None` before first `comptags -N`).
    pub current_set: Option<usize>,
    /// Tags already used / succeeded in earlier sets.
    pub used_tags: Vec<SmallBytes>,
    /// Iteration cursors for `comptags -A <tag> <var> <specvar>`.
    pub label_cursors: FxHashMap<SmallBytes, usize>,
}

/// One group prepared by `compdescribe -i/-I` and consumed by `compdescribe -g`.
#[derive(Clone, Debug)]
pub struct CompDescribeGroup {
    pub compadd_args: Vec<SmallBytes>,
    pub matches: Vec<SmallBytes>,
    pub displays: Vec<SmallBytes>,
    pub has_descriptions: bool,
}

/// Active `compdescribe` iteration state.
#[derive(Clone, Debug, Default)]
pub struct CompDescribeState {
    pub groups: Vec<CompDescribeGroup>,
    pub next_index: usize,
}

/// Computed `comparguments -i` state queried by `-D`, `-O`, `-s`, `-L`, `-W`, `-M`, `-a`, `-n`.
#[derive(Clone, Debug, Default)]
pub struct CompArgumentsState {
    /// True if `comparguments -i` rejected the command line (e.g., all sets disabled or unexpected arg with no arg specs).
    pub init_failed: bool,
    /// Active argument specs at the cursor (`-D descrs actions subcs`).
    pub descrs: Vec<SmallBytes>,
    pub actions: Vec<SmallBytes>,
    pub subcs: Vec<SmallBytes>,
    /// Option completion lists (`-O next direct odirect equal`).
    pub opt_next: Vec<SmallBytes>,
    pub opt_direct: Vec<SmallBytes>,
    pub opt_odirect: Vec<SmallBytes>,
    pub opt_equal: Vec<SmallBytes>,
    /// Whether options may be offered at the cursor (`-O` exit 0 vs 1 vs 2).
    pub allow_opts: bool,
    /// When true and no options remain to add, `-O` returns exit status `2` (complete exact option).
    pub exact_opt_only: bool,
    /// Single-letter option stacking mode for `-s <var>` (`None` -> returns 1).
    pub single_mode: Option<SmallBytes>,
    /// Normal non-option arguments collected before/around cursor (`-W line ...`).
    pub line_args: Vec<SmallBytes>,
    /// Option arguments map (`-W ... opt_args`), storing raw argument vectors per option.
    pub opt_args: FxHashMap<SmallBytes, Vec<SmallBytes>>,
    /// `-M` matcher string for `comparguments -M <var>`.
    pub matcher: SmallBytes,
    /// True if any spec defines normal (positional/rest) arguments (`comparguments -a` returns 0).
    pub has_normal_args: bool,
    /// 1-based `$words` index of the first normal argument (`comparguments -n <var>`).
    pub normarg_idx: Option<usize>,
    /// Byte prefix to move from `$PREFIX` into `$IPREFIX` on `-D` (e.g. `-a` or `--opt=`).
    pub prefix_strip_len: usize,
    /// Optional `$words` slice range `(start_idx, end_idx)` for `*::` / `*:::` / `:*pat:::` on `-D`.
    pub words_slice: Option<(usize, usize)>,
    /// Lookup table for `comparguments -L <opt> descrs actions subcs`.
    pub opt_first_arg: FxHashMap<SmallBytes, (SmallBytes, SmallBytes, SmallBytes)>,
}

/// Persistent menu-completion state across consecutive `complete-word` invocations.
#[derive(Clone, Debug, Default)]
pub struct CompMenuState {
    pub active: bool,
    pub orig_buffer: SmallBytes,
    pub orig_cursor_byte: usize,
    pub word_start: usize,
    pub word_end: usize,
    pub quote_char: Option<u8>,
    pub matches: Vec<CompMatch>,
    pub current_index: Option<usize>,
    pub last_groups: Vec<CompGroup>,
    pub list_shown: bool,
    /// True after the first Tab under `BASHAUTOLIST` when listing was deferred to the second Tab.
    pub bash_pending: bool,
    pub last_lbuffer: SmallBytes,
    pub last_rbuffer: SmallBytes,
}

/// Active per-invocation completion session (alive while `_main_complete` executes).
#[derive(Clone, Debug, Default)]
pub struct CompletionSession {
    pub active: bool,
    pub widget_builtin: SmallBytes,
    pub groups: Vec<CompGroup>,
    pub group_order: Vec<SmallBytes>,
    pub tags_stack: Vec<CompTagsFrame>,
    pub describe: Option<CompDescribeState>,
    pub arguments: Option<CompArgumentsState>,
    pub word_start: usize,
    pub word_end: usize,
    pub quote_char: Option<u8>,
    pub raw_word: SmallBytes,
    pub compadd_errors: Vec<SmallBytes>,
    /// Unambiguous string produced by `-M` match-spec `Cline` joining, if any.
    pub cline_unambig: Option<SmallBytes>,
    /// 0-based byte offset within `cline_unambig` where the cursor should land.
    pub cline_cursor_byte: usize,
    /// Colon-separated `$compstate[insert_positions]` computed from the joined `Cline`.
    pub cline_insert_positions: SmallBytes,
}

impl CompletionSession {
    /// Returns total match count across all groups (excluding hidden `-n` matches? Zsh counts all!).
    #[must_use]
    pub fn total_matches(&self) -> usize {
        self.groups.iter().map(|g| g.matches.len()).sum()
    }

    /// Estimates the number of terminal lines needed to display the current list.
    #[must_use]
    pub fn estimated_list_lines(&self) -> usize {
        let mut lines = 0usize;
        for g in &self.groups {
            if !g.matches.is_empty() {
                lines += g.explanations.len();
            }
            lines += g.messages.len();
            let visible = g.matches.iter().filter(|m| !m.hidden).count();
            if visible > 0 {
                if g.matches.iter().any(|m| m.list_one_per_line) {
                    lines += visible;
                } else {
                    lines += visible.div_ceil(4);
                }
            }
        }
        lines
    }

    /// Finds or creates the group matching `(name, sorted)` in insertion order.
    pub fn group_mut(&mut self, name: &[u8], sorted: bool) -> &mut CompGroup {
        if let Some(pos) = self
            .groups
            .iter()
            .position(|g| g.name.as_bytes() == name && g.sorted == sorted)
        {
            return &mut self.groups[pos];
        }
        self.groups
            .push(CompGroup::new(SmallBytes::from_slice(name), sorted));
        let last = self.groups.len() - 1;
        &mut self.groups[last]
    }
}

/// Single candidate inside a [`CompOverlayGroup`] handed from `osh-builtins` to `osh-zle`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct CompOverlayItem {
    /// Text inserted into the line buffer to replace `word_start..word_end`.
    pub insertion: SmallBytes,
    /// Cursor byte offset relative to the start of `insertion`.
    pub cursor_offset: usize,
    /// Plain display label rendered when selected or without `ZLS_COLORS`.
    pub display: SmallBytes,
    /// Optional `ZLS_COLORS`-styled display label rendered when unselected.
    pub styled_display: Option<SmallBytes>,
}

/// Group of completion items with optional expanded description headers and messages.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct CompOverlayGroup {
    /// Expanded `-X` description header lines rendered when `items` is non-empty.
    pub headers: Vec<SmallBytes>,
    /// Expanded `-x` unconditional message lines.
    pub messages: Vec<SmallBytes>,
    /// True when any item in the group requested `-l` (one entry per line).
    pub one_per_line: bool,
    /// Visible completion candidates belonging to this group.
    pub items: Vec<CompOverlayItem>,
}

/// Structured completion menu snapshot rendered in-place below the prompt by `osh-zle`.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct CompOverlay {
    /// Full line buffer captured before menu selection mutates the line.
    pub orig_buffer: SmallBytes,
    /// Cursor byte offset inside `orig_buffer`.
    pub orig_cursor_byte: usize,
    /// Start byte offset of the replaced word inside `orig_buffer`.
    pub word_start: usize,
    /// End byte offset of the replaced word inside the current buffer.
    pub word_end: usize,
    /// Ordered non-empty completion groups to render.
    pub groups: Vec<CompOverlayGroup>,
    /// Index into the flattened visible item list when menu selection is active.
    pub selected: Option<usize>,
}

/// Pending overlay command written by `osh-builtins` and consumed by `osh-zle`.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub enum CompOverlayAction {
    /// Leave the existing editor overlay unchanged.
    #[default]
    None,
    /// Replace the editor overlay with a newly rendered completion snapshot.
    Show(CompOverlay),
    /// Clear any active editor completion overlay.
    Clear,
}

/// Programmable completion of both dialects.
///
/// [`crate::ShellState`] shares it with logical subshells until one of them writes to it.
#[derive(Clone, Debug, Default)]
pub struct CompletionState {
    /// `compdef` assignments of commands to completion functions.
    pub defs: CompDefTable,
    /// Bash `complete` specifications.
    pub bash: BashCompletions,
    pub session: CompletionSession,
    pub menu: CompMenuState,
    /// When set, `zle -R` or the completion driver flushes this formatted list once.
    pub pending_list_output: Option<Vec<u8>>,
    /// Pending structured overlay update consumed by `osh-zle` after widget execution.
    pub overlay_action: CompOverlayAction,
    /// Byte length of an auto-removable suffix just inserted by completion (e.g. `' '` or `'='`).
    pub auto_suffix_len: usize,
    /// Trailing suffix byte for `auto_suffix_len` (used by ZLE `iremovesuffix`).
    pub auto_suffix_char: Option<u8>,
}

impl CompletionState {
    /// Clears menu state on any non-completion editing command or new line.
    pub fn reset_menu(&mut self) {
        self.menu = CompMenuState::default();
        self.pending_list_output = None;
        self.overlay_action = CompOverlayAction::None;
    }

    /// Takes the pending [`CompOverlayAction`], leaving [`CompOverlayAction::None`].
    pub fn take_overlay_action(&mut self) -> CompOverlayAction {
        std::mem::take(&mut self.overlay_action)
    }

    /// Clears any pending auto-removable completion suffix.
    pub fn clear_auto_suffix(&mut self) {
        self.auto_suffix_len = 0;
        self.auto_suffix_char = None;
    }
}
