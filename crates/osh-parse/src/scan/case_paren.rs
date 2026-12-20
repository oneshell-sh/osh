use smallvec::SmallVec;

use super::heredoc::HereDocScan;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum CaseStage {
    Header,
    Pattern {
        pat_parens: usize,
        first_pattern_word: bool,
    },
    Body {
        body_parens: usize,
    },
}

/// Tracks nested `case ... esac` frames while scanning balanced parentheses in
/// shell command/process substitutions (`$(...)`, `<(...)`, `>(...)`, `=(...)`).
///
/// Outside `case` patterns, `(` and `)` balance normally. Inside a `case` pattern
/// list, an arm-terminating `)` transitions to `CaseStage::Body` instead of
/// closing the enclosing substitution.
#[derive(Debug)]
pub struct CaseParenTracker {
    depth: usize,
    cases: SmallVec<[CaseStage; 2]>,
    word: SmallVec<[u8; 8]>,
    word_invalid: bool,
    cmd_pos: bool,
    brace_can_close: bool,
    pub(crate) heredocs: HereDocScan,
}

impl Default for CaseParenTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CaseParenTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            depth: 1,
            cases: SmallVec::new(),
            word: SmallVec::new(),
            word_invalid: false,
            cmd_pos: true,
            brace_can_close: true,
            heredocs: HereDocScan::default(),
        }
    }

    /// Returns `true` when `}` in a Bash `${ ... }` command substitution closes a command group.
    #[must_use]
    pub fn can_close_brace(&self) -> bool {
        self.is_between_words()
            && self.brace_can_close
            && !matches!(
                self.cases.last(),
                Some(CaseStage::Header | CaseStage::Pattern { .. })
            )
    }

    /// Returns `true` if a command can start here.
    #[must_use]
    pub fn is_at_command(&self) -> bool {
        self.cmd_pos
            && self.is_between_words()
            && !matches!(
                self.cases.last(),
                Some(CaseStage::Header | CaseStage::Pattern { .. })
            )
    }

    #[inline]
    pub fn on_opaque_part(&mut self) {
        self.word_invalid = true;
        self.brace_can_close = false;
    }

    /// Returns `true` if a word, and so a comment, can start here.
    #[inline]
    #[must_use]
    pub fn is_between_words(&self) -> bool {
        self.word.is_empty() && !self.word_invalid
    }

    #[inline]
    pub fn on_whitespace(&mut self) {
        self.flush_word();
    }

    #[inline]
    pub fn on_newline(&mut self) {
        self.flush_word();
        if !matches!(
            self.cases.last(),
            Some(CaseStage::Header | CaseStage::Pattern { .. })
        ) {
            self.cmd_pos = true;
            self.brace_can_close = true;
        }
    }

    /// Handles `;` and reports whether `next` forms a 2-byte `case` arm terminator
    /// (`;;`, `;&`, `;|`) that the caller should consume alongside `;`.
    pub fn on_semi(&mut self, next: Option<u8>) -> bool {
        self.flush_word();
        if matches!(next, Some(b';' | b'&' | b'|')) {
            if let Some(CaseStage::Body { body_parens: 0 }) = self.cases.last_mut() {
                *self.cases.last_mut().expect("checked") = CaseStage::Pattern {
                    pat_parens: 0,
                    first_pattern_word: true,
                };
                self.cmd_pos = false;
                self.brace_can_close = false;
            }
            return true;
        }
        if !matches!(
            self.cases.last(),
            Some(CaseStage::Header | CaseStage::Pattern { .. })
        ) {
            self.cmd_pos = true;
            self.brace_can_close = true;
        }
        false
    }

    #[inline]
    pub fn on_amp_or_pipe(&mut self) {
        self.on_amp_or_pipe_byte(b'&');
    }

    #[inline]
    pub fn on_amp_or_pipe_byte(&mut self, b: u8) {
        self.flush_word();
        if let Some(CaseStage::Pattern {
            first_pattern_word, ..
        }) = self.cases.last_mut()
        {
            *first_pattern_word = false;
        } else if !matches!(self.cases.last(), Some(CaseStage::Header)) {
            self.cmd_pos = true;
            self.brace_can_close = b == b'&';
        }
    }

    pub fn on_lparen(&mut self) {
        self.flush_word();
        match self.cases.last_mut() {
            Some(CaseStage::Pattern {
                pat_parens,
                first_pattern_word,
            }) => {
                *pat_parens += 1;
                *first_pattern_word = false;
            }
            Some(CaseStage::Body { body_parens }) => {
                *body_parens += 1;
                self.depth += 1;
                self.cmd_pos = true;
                self.brace_can_close = true;
            }
            Some(CaseStage::Header) | None => {
                self.depth += 1;
                self.cmd_pos = true;
                self.brace_can_close = true;
            }
        }
    }

    /// Handles `)` and returns `true` when it closes the outer substitution (`depth == 0`).
    pub fn on_rparen(&mut self, next_byte: Option<u8>) -> bool {
        self.flush_word();
        match self.cases.last_mut() {
            Some(CaseStage::Pattern { pat_parens, .. }) => {
                if *pat_parens > 0 {
                    *pat_parens -= 1;
                    if *pat_parens == 0 && is_case_pat_rparen_follower(next_byte) {
                        *self.cases.last_mut().expect("checked") =
                            CaseStage::Body { body_parens: 0 };
                        self.cmd_pos = true;
                        self.brace_can_close = true;
                    }
                } else {
                    *self.cases.last_mut().expect("checked") = CaseStage::Body { body_parens: 0 };
                    self.cmd_pos = true;
                    self.brace_can_close = true;
                }
                false
            }
            Some(CaseStage::Body { body_parens }) if *body_parens > 0 => {
                *body_parens -= 1;
                self.depth -= 1;
                self.cmd_pos = false;
                self.brace_can_close = true;
                self.depth == 0
            }
            _ => {
                self.depth -= 1;
                self.cmd_pos = false;
                self.brace_can_close = true;
                self.depth == 0
            }
        }
    }

    /// Handles `{` at word boundary inside a Bash `${ ... }` command substitution.
    pub fn on_lbrace(&mut self, next_byte: Option<u8>) -> bool {
        if self.can_close_brace() && is_brace_keyword_follower(next_byte) {
            self.depth += 1;
            self.cmd_pos = true;
            self.brace_can_close = true;
            return true;
        }
        self.on_word_byte(b'{');
        false
    }

    /// Handles `}` inside a Bash `${ ... }` command substitution.
    pub fn on_rbrace(&mut self) -> bool {
        self.flush_word();
        if self.can_close_brace() {
            self.depth -= 1;
            self.cmd_pos = false;
            self.brace_can_close = true;
            return self.depth == 0;
        }
        self.on_word_byte(b'}');
        false
    }

    #[inline]
    pub fn on_word_byte(&mut self, b: u8) {
        if !self.word_invalid {
            if self.word.len() < 8 {
                self.word.push(b);
            } else {
                self.word_invalid = true;
            }
        }
    }

    fn flush_word(&mut self) {
        if self.word.is_empty() && !self.word_invalid {
            return;
        }
        let kw = if self.word_invalid {
            None
        } else {
            Some(self.word.as_slice())
        };
        match self.cases.last() {
            Some(CaseStage::Header) => {
                if kw == Some(b"in") {
                    *self.cases.last_mut().expect("checked") = CaseStage::Pattern {
                        pat_parens: 0,
                        first_pattern_word: true,
                    };
                    self.cmd_pos = false;
                }
            }
            Some(CaseStage::Pattern {
                pat_parens: 0,
                first_pattern_word: true,
            }) => {
                if kw == Some(b"esac") {
                    self.cases.pop();
                    self.cmd_pos = false;
                    self.brace_can_close = true;
                }
            }
            Some(CaseStage::Pattern { .. }) => {}
            Some(CaseStage::Body { body_parens: 0 }) => {
                if self.cmd_pos && kw == Some(b"esac") {
                    self.cases.pop();
                    self.cmd_pos = false;
                    self.brace_can_close = true;
                } else {
                    apply_cmd_word(
                        &mut self.cases,
                        &mut self.cmd_pos,
                        &mut self.brace_can_close,
                        kw,
                    );
                }
            }
            _ => apply_cmd_word(
                &mut self.cases,
                &mut self.cmd_pos,
                &mut self.brace_can_close,
                kw,
            ),
        }
        self.word.clear();
        self.word_invalid = false;
    }
}

fn apply_cmd_word(
    cases: &mut SmallVec<[CaseStage; 2]>,
    cmd_pos: &mut bool,
    brace_can_close: &mut bool,
    kw: Option<&[u8]>,
) {
    if *cmd_pos && kw == Some(b"case") {
        cases.push(CaseStage::Header);
        *cmd_pos = false;
        *brace_can_close = false;
    } else {
        let stays_cmd = *cmd_pos
            && matches!(
                kw,
                Some(b"then" | b"do" | b"else" | b"elif" | b"!" | b"time" | b"{")
            );
        *brace_can_close = stays_cmd || (*cmd_pos && matches!(kw, Some(b"fi" | b"done" | b"esac")));
        *cmd_pos = stays_cmd;
    }
}

#[inline]
fn is_brace_keyword_follower(next: Option<u8>) -> bool {
    matches!(
        next,
        None | Some(b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'#' | b']')
    )
}

#[inline]
fn is_case_pat_rparen_follower(next: Option<u8>) -> bool {
    matches!(
        next,
        None | Some(b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'#')
    )
}
