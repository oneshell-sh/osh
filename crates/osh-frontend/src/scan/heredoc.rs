//! Finds the here-documents in shell code, whose bodies have no quotes or parentheses that count.

use std::collections::VecDeque;

use super::is_meta;

/// The here-documents whose bodies start on the next line.
#[derive(Default, Debug)]
pub(crate) struct HereDocScan {
    pending: VecDeque<HereDocEnd>,
}

#[derive(Debug)]
struct HereDocEnd {
    delimiter: Vec<u8>,
    quoted: bool,
    strip_tabs: bool,
}

/// Outcome of scanning pending here-document bodies inside a command substitution.
pub(crate) struct HereDocBodyScan {
    pub(crate) len: usize,
    pub(crate) skip_before_rparen: usize,
    pub(crate) eof_delimited: Option<Vec<u8>>,
    pub(crate) closed_by_rparen: bool,
}

impl HereDocScan {
    /// Returns the length of the `<<` or `<<<` that `peek` gives, with the delimiter after a `<<`.
    pub(crate) fn operator_len(&mut self, peek: impl Fn(usize) -> Option<u8>) -> usize {
        if peek(2) == Some(b'<') {
            return 3;
        }
        let strip_tabs = peek(2) == Some(b'-');
        let mut i = 2 + usize::from(strip_tabs);
        while matches!(peek(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        let (start, mut delimiter, mut quote, mut quoted) = (i, Vec::new(), None, false);
        while let Some(b) = peek(i) {
            match b {
                _ if quote == Some(b) => quote = None,
                b'\\' if quote != Some(b'\'') && peek(i + 1) == Some(b'\n') => {
                    i += 2;
                    continue;
                }
                b'\\' if quote != Some(b'\'') => {
                    quoted = true;
                    i += 1;
                    delimiter.extend(peek(i));
                }
                b'\'' | b'"' if quote.is_none() => {
                    quoted = true;
                    quote = Some(b);
                }
                _ if quote.is_none() && is_meta(b) => break,
                b'\t' if strip_tabs && delimiter.is_empty() => {}
                _ => delimiter.push(b),
            }
            i += 1;
        }
        if i > start {
            self.pending.push_back(HereDocEnd {
                delimiter,
                quoted,
                strip_tabs,
            });
        }
        i
    }

    /// Returns the length of the bodies that start where `peek` does.
    ///
    /// In Bash, code in parentheses can end on the line of the delimiter.
    pub(crate) fn bodies_len(&mut self, zsh: bool, peek: impl Fn(usize) -> Option<u8>) -> usize {
        self.bodies_scan(zsh, peek).len
    }

    /// Returns the number of pending here-documents whose bodies have not yet started.
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Scans all pending here-document bodies and reports any EOF-delimited termination.
    pub(crate) fn bodies_scan(
        &mut self,
        zsh: bool,
        peek: impl Fn(usize) -> Option<u8>,
    ) -> HereDocBodyScan {
        let mut len = 0;
        let mut skip_before_rparen = 0;
        let mut eof_delimited = None;
        let mut closed_by_rparen = false;
        while let Some(heredoc) = self.pending.pop_front() {
            let res = heredoc.body_end(len, zsh, &peek);
            len = res.len;
            skip_before_rparen = res.skip_before_rparen;
            if res.eof_delimited.is_some() {
                eof_delimited = res.eof_delimited;
                closed_by_rparen = res.closed_by_rparen;
                break;
            }
        }
        HereDocBodyScan {
            len,
            skip_before_rparen,
            eof_delimited,
            closed_by_rparen,
        }
    }
}

impl HereDocEnd {
    fn body_end(
        &self,
        start: usize,
        zsh: bool,
        peek: impl Fn(usize) -> Option<u8>,
    ) -> HereDocBodyScan {
        let mut line_start = start;
        loop {
            let mut i = line_start;
            while self.strip_tabs && peek(i) == Some(b'\t') {
                i += 1;
            }
            let mut line = Vec::new();
            let mut saw_newline = false;
            while let Some(b) = peek(i) {
                i += 1;
                if b == b'\n' {
                    let escapes = line.iter().rev().take_while(|&&b| b == b'\\').count();
                    if self.quoted || escapes % 2 == 0 {
                        saw_newline = true;
                        break;
                    }
                    line.pop();
                    continue;
                }
                line.push(b);
            }
            if line == self.delimiter {
                return HereDocBodyScan {
                    len: i,
                    skip_before_rparen: 0,
                    eof_delimited: None,
                    closed_by_rparen: false,
                };
            }
            if !zsh
                && let Some(rest) = line.strip_prefix(self.delimiter.as_slice())
                && rest.contains(&b')')
            {
                let newline = usize::from(saw_newline);
                let spaces = rest
                    .iter()
                    .take_while(|&&b| matches!(b, b' ' | b'\t'))
                    .count();
                return HereDocBodyScan {
                    len: i - newline - rest.len(),
                    skip_before_rparen: spaces,
                    eof_delimited: Some(self.delimiter.clone()),
                    closed_by_rparen: true,
                };
            }
            if peek(i).is_none() {
                return HereDocBodyScan {
                    len: i,
                    skip_before_rparen: 0,
                    eof_delimited: Some(self.delimiter.clone()),
                    closed_by_rparen: false,
                };
            }
            line_start = i;
        }
    }
}
