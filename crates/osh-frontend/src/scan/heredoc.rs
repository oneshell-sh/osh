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
        let mut len = 0;
        while let Some(heredoc) = self.pending.pop_front() {
            len = heredoc.body_end(len, zsh, &peek);
        }
        len
    }
}

impl HereDocEnd {
    fn body_end(&self, start: usize, zsh: bool, peek: impl Fn(usize) -> Option<u8>) -> usize {
        let mut line_start = start;
        loop {
            let mut i = line_start;
            while self.strip_tabs && peek(i) == Some(b'\t') {
                i += 1;
            }
            let mut line = Vec::new();
            while let Some(b) = peek(i) {
                i += 1;
                if b == b'\n' {
                    let escapes = line.iter().rev().take_while(|&&b| b == b'\\').count();
                    if self.quoted || escapes % 2 == 0 {
                        break;
                    }
                    line.pop();
                    continue;
                }
                line.push(b);
            }
            if line == self.delimiter || peek(i).is_none() && i == line_start {
                return i;
            }
            if !zsh
                && let Some(rest) = line.strip_prefix(self.delimiter.as_slice())
                && rest.contains(&b')')
            {
                let newline = usize::from(peek(i - 1) == Some(b'\n'));
                return i - newline - rest.len();
            }
            line_start = i;
        }
    }
}
