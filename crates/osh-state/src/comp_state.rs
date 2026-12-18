//! Runtime state for Zsh programmable completion (`zsh/complete`, `zsh/computil`, `zsh/complist`).
//!
//! Stored lazily behind `Option<Box<CompletionRuntime>>` on [`crate::ShellState`] so
//! non-interactive shell startups pay zero allocation cost.

use osh_core::SmallBytes;
use rustc_hash::FxHashMap;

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

/// Minimal `comparguments` parse state for positional/option completion (`_arguments`).
#[derive(Clone, Debug, Default)]
pub struct CompArgumentsState {
    pub cur_arg_index: usize,
    pub specs: Vec<CompArgSpec>,
    pub opt_specs: Vec<CompOptSpec>,
    pub used_opts: Vec<SmallBytes>,
    pub current_is_opt: bool,
    pub current_opt_arg_idx: Option<(usize, usize)>,
    pub done: bool,
}

/// One positional argument spec parsed by `comparguments -i/-I`.
#[derive(Clone, Debug)]
pub struct CompArgSpec {
    /// 1-based position (`None` for rest `*` specs).
    pub pos: Option<usize>,
    pub message: SmallBytes,
    pub action: SmallBytes,
    pub rest_mode: u8,
}

/// One option spec parsed by `comparguments -i/-I`.
#[derive(Clone, Debug)]
pub struct CompOptSpec {
    pub name: SmallBytes,
    pub description: SmallBytes,
    pub excludes: Vec<SmallBytes>,
    pub repeatable: bool,
    pub arg_specs: Vec<(SmallBytes, SmallBytes)>,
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

/// Top-level completion runtime state stored lazily on [`crate::ShellState`].
#[derive(Clone, Debug, Default)]
pub struct CompletionRuntime {
    pub session: CompletionSession,
    pub menu: CompMenuState,
    /// When set, `zle -R` or the completion driver flushes this formatted list once.
    pub pending_list_output: Option<Vec<u8>>,
}

impl CompletionRuntime {
    /// Clears menu state on any non-completion editing command or new line.
    pub fn reset_menu(&mut self) {
        self.menu = CompMenuState::default();
        self.pending_list_output = None;
    }
}
