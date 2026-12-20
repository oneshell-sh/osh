//! What the source said where the meaning of a node is not enough.

use osh_core::{SmallBytes, Span};

use crate::ids::{ArithId, WordId};
use crate::stmt::{ArithNumberFormat, ArithText, HirUnit, Reworded};
use crate::word::WordPart;

impl ArithText {
    /// Words an error in the Bash manner: the expression, what is wrong, and where.
    #[must_use]
    pub fn describe(&self, message: &str) -> String {
        Self::describe_at(self.text.as_bytes(), self.token as usize, message)
    }

    /// Like [`Self::describe`], for an error in `text` from byte `token` on.
    #[must_use]
    pub fn describe_at(text: &[u8], token: usize, message: &str) -> String {
        let blanks = text
            .iter()
            .take_while(|b| matches!(b, b' ' | b'\t'))
            .count();
        format!(
            "{}: {message} (error token is \"{}\")",
            String::from_utf8_lossy(&text[blanks..]),
            String::from_utf8_lossy(text.get(token..).unwrap_or_default()),
        )
    }
}

impl HirUnit {
    /// Keeps how `word` was written, unless the word tells.
    pub fn record_text(&mut self, word: WordId, text: &[u8]) {
        if self.plain_text(word) != Some(text)
            && let Err(at) = self.word_texts.binary_search_by_key(&word, |t| t.0)
        {
            let text = SmallBytes::from_slice(text);
            self.word_texts.insert(at, (word, text));
        }
    }

    /// Returns `word` as it was written.
    #[must_use]
    pub fn written_text(&self, word: WordId) -> &[u8] {
        if let Ok(at) = self.word_texts.binary_search_by_key(&word, |t| t.0) {
            return self.word_texts[at].1.as_bytes();
        }
        self.plain_text(word)
            .or_else(|| self.source_slice(self.word(word)?.1))
            .unwrap_or_default()
    }

    /// Returns the outermost reworded parts of `word`, in the order of the text, if the source has
    /// the word as it was written.
    #[must_use]
    pub fn reworded_in(&self, word: WordId) -> Vec<(&Reworded, Span)> {
        let Some(&(_, word_span)) = self.word(word) else {
            return Vec::new();
        };
        if self.reworded.is_empty() || self.word_texts.binary_search_by_key(&word, |t| t.0).is_ok()
        {
            return Vec::new();
        }
        let mut found: Vec<_> = self
            .reworded
            .iter()
            .map(|(part, span)| (part, *span))
            .filter(|(part, span)| {
                // Code has parentheses around it. Without them it is what contains the word.
                let margin = u32::from(matches!(part, Reworded::Code(_)));
                word_span.start + margin <= span.start && span.end + margin <= word_span.end
            })
            .collect();
        found.sort_by_key(|(_, span)| (span.start, std::cmp::Reverse(span.end)));
        let mut end = 0;
        found.retain(|(_, span)| {
            let is_outer = span.start >= end;
            if is_outer {
                end = span.end;
            }
            is_outer
        });
        found
    }

    /// The text of a word, if it has no quotes and expansions.
    #[must_use]
    pub fn plain_text(&self, word: WordId) -> Option<&[u8]> {
        match self.word(word)?.0.parts.as_slice() {
            [] => Some(b""),
            [
                WordPart::Literal {
                    bytes,
                    quoted: false,
                },
            ] => Some(bytes.as_bytes()),
            _ => None,
        }
    }

    /// Returns the source text recorded for node `id`, if any.
    #[must_use]
    pub fn arith_text(&self, id: ArithId) -> Option<&ArithText> {
        let at = self.arith_texts.binary_search_by_key(&id, |t| t.id).ok()?;
        self.arith_texts.get(at)
    }

    /// Returns the number format recorded for node `id`, if any.
    #[must_use]
    pub fn arith_format(&self, id: ArithId) -> Option<&ArithNumberFormat> {
        if self.arith_formats.is_empty() {
            return None;
        }
        let at = self
            .arith_formats
            .binary_search_by_key(&id, |f| f.id)
            .ok()?;
        self.arith_formats.get(at)
    }
}
