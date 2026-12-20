use osh_core::SmallBytes;
use osh_hir::{WordExpr, WordPart};
use smallvec::SmallVec;

/// Collects the parts of a word. Adjacent ordinary characters become one literal.
pub(super) struct WordBuilder {
    parts: SmallVec<[WordPart; 1]>,
    literal: Vec<u8>,
    /// Ordinary characters count as quoted: they are no glob operators.
    quoted: bool,
}

impl WordBuilder {
    pub(super) fn new(quoted: bool) -> Self {
        Self {
            parts: SmallVec::new(),
            literal: Vec::new(),
            quoted,
        }
    }

    pub(super) fn byte(&mut self, b: u8) {
        self.literal.push(b);
    }

    pub(super) fn bytes(&mut self, bytes: &[u8]) {
        self.literal.extend_from_slice(bytes);
    }

    pub(super) fn push(&mut self, part: WordPart) {
        match part {
            WordPart::Literal { bytes, quoted } if quoted == self.quoted && !bytes.is_empty() => {
                self.bytes(bytes.as_bytes());
            }
            part => {
                self.flush();
                self.parts.push(part);
            }
        }
    }

    /// Adds text that was quoted, which keeps the word even if the text is empty.
    pub(super) fn push_quoted(&mut self, bytes: SmallBytes) {
        self.flush();
        self.parts.push(WordPart::Literal {
            bytes,
            quoted: true,
        });
    }

    pub(super) fn flush(&mut self) {
        if !self.literal.is_empty() {
            self.parts.push(WordPart::Literal {
                bytes: SmallBytes::from(std::mem::take(&mut self.literal)),
                quoted: self.quoted,
            });
        }
    }

    pub(super) fn into_parts(mut self) -> SmallVec<[WordPart; 1]> {
        self.flush();
        self.parts
    }

    pub(super) fn into_word(self) -> WordExpr {
        WordExpr {
            parts: self.into_parts(),
            concat_override: None,
        }
    }
}
