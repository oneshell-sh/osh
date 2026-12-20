//! The ways in which Bash quotes text so that a shell reads it back.

/// Writes quoted text. Every method appends to `out`.
#[derive(Copy, Clone, Debug)]
pub struct BashQuoter {
    /// Whether the locale has characters of more than one byte. Without them, such bytes are
    /// written as numbers.
    pub utf8: bool,
}

impl BashQuoter {
    /// Returns the length of the printable character at the start of `text`.
    fn printable_len(self, text: &[u8]) -> Option<usize> {
        match *text.first()? {
            b' '..=b'~' => Some(1),
            byte if byte.is_ascii() || !self.utf8 => None,
            _ => {
                let text = &text[..text.len().min(4)];
                let valid = std::str::from_utf8(text)
                    .or_else(|err| std::str::from_utf8(&text[..err.valid_up_to()]));
                let first = valid.ok()?.chars().next()?;
                (!first.is_control()).then_some(first.len_utf8())
            }
        }
    }

    fn is_printable(self, mut text: &[u8]) -> bool {
        while let Some(len) = self.printable_len(text) {
            text = &text[len..];
        }
        text.is_empty()
    }

    /// Writes `$'text'`.
    fn ansi_c(self, mut text: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(b"$'");
        while let Some(&byte) = text.first() {
            let len = self.printable_len(text).unwrap_or(0);
            let letter = match byte {
                0x07 => b'a',
                0x08 => b'b',
                0x0b => b'v',
                0x0c => b'f',
                0x1b => b'E',
                b'\n' => b'n',
                b'\r' => b'r',
                b'\t' => b't',
                b'\\' | b'\'' => byte,
                _ if len > 0 => {
                    out.extend_from_slice(&text[..len]);
                    text = &text[len..];
                    continue;
                }
                _ => {
                    out.extend_from_slice(format!("\\{byte:03o}").as_bytes());
                    text = &text[1..];
                    continue;
                }
            };
            out.extend_from_slice(&[b'\\', letter]);
            text = &text[1..];
        }
        out.push(b'\'');
    }

    /// Writes `'text'`.
    pub fn single(self, text: &[u8], out: &mut Vec<u8>) {
        if text == b"'" {
            out.extend_from_slice(b"\\'");
            return;
        }
        out.push(b'\'');
        for (i, part) in text.split(|&b| b == b'\'').enumerate() {
            if i > 0 {
                out.extend_from_slice(b"'\\''");
            }
            out.extend_from_slice(part);
        }
        out.push(b'\'');
    }

    /// Quotes a value as `${name@Q}` does, which is always in quotes.
    pub fn value(self, text: &[u8], out: &mut Vec<u8>) {
        if self.is_printable(text) {
            self.single(text, out);
        } else {
            self.ansi_c(text, out);
        }
    }

    /// Quotes a value as `declare -p` does.
    pub fn double(self, text: &[u8], out: &mut Vec<u8>) {
        if !self.is_printable(text) {
            return self.ansi_c(text, out);
        }
        out.push(b'"');
        for &b in text {
            if matches!(b, b'\\' | b'"' | b'$' | b'`') {
                out.push(b'\\');
            }
            out.push(b);
        }
        out.push(b'"');
    }

    /// Quotes `text` as `$'...'` only when it contains non-printable bytes or invalid UTF-8
    /// (for Bash diagnostic messages such as `command not found` and `cd`).
    #[must_use]
    pub fn ansi_c_if_unprintable(self, text: &[u8]) -> std::borrow::Cow<'_, str> {
        if self.is_printable(text) {
            String::from_utf8_lossy(text)
        } else {
            let mut out = Vec::with_capacity(text.len() + 8);
            self.ansi_c(text, &mut out);
            std::borrow::Cow::Owned(String::from_utf8_lossy(&out).into_owned())
        }
    }

    /// Quotes a word as `set -x` does, only if a shell would not read it back as it is.
    pub fn word(self, text: &[u8], out: &mut Vec<u8>) {
        if text.is_empty() {
            out.extend_from_slice(b"''");
        } else if self.needs_quotes(text) {
            self.value(text, out);
        } else {
            out.extend_from_slice(text);
        }
    }

    /// Returns `true` if a shell would not read `text` back as it is.
    #[must_use]
    pub fn needs_quotes(self, text: &[u8]) -> bool {
        let is_special = |(i, b): (usize, &u8)| match b {
            b'#' => i == 0,
            b'~' => is_tilde_place(text, i),
            _ => is_meta(*b),
        };
        !self.is_printable(text) || text.iter().enumerate().any(is_special)
    }

    /// Quotes a word as `printf %q` does.
    pub fn backslash(self, text: &[u8], out: &mut Vec<u8>) {
        if text.is_empty() {
            out.extend_from_slice(b"''");
            return;
        }
        if !self.is_printable(text) {
            return self.ansi_c(text, out);
        }
        for (i, &b) in text.iter().enumerate() {
            let is_special = match b {
                b',' => true,
                b'#' => i == 0,
                b'~' => is_tilde_place(text, i),
                _ => is_meta(b),
            };
            if is_special {
                out.push(b'\\');
            }
            out.push(b);
        }
    }
}

/// Returns `true` if a `~` at `index` can be a home directory.
fn is_tilde_place(text: &[u8], index: usize) -> bool {
    index == 0 || matches!(text[index - 1], b'=' | b':')
}

fn is_meta(b: u8) -> bool {
    b" '\"\\|&;()<>!{}*[?]^$`".contains(&b)
}

#[cfg(test)]
mod tests {
    use super::BashQuoter;

    fn quoted(quote: impl Fn(BashQuoter, &[u8], &mut Vec<u8>), utf8: bool, text: &str) -> String {
        let mut out = Vec::new();
        quote(BashQuoter { utf8 }, text.as_bytes(), &mut out);
        String::from_utf8(out).expect("quoted text is UTF-8")
    }

    #[test]
    fn each_style_is_that_of_bash() {
        let text = "a,b c~=~#'$x";
        assert_eq!(
            quoted(BashQuoter::backslash, true, text),
            r"a\,b\ c~=\~#\'\$x"
        );
        assert_eq!(quoted(BashQuoter::value, true, text), r"'a,b c~=~#'\''$x'");
        assert_eq!(quoted(BashQuoter::double, true, text), r#""a,b c~=~#'\$x""#);
        assert_eq!(quoted(BashQuoter::word, true, "a,b"), "a,b");
        assert_eq!(quoted(BashQuoter::word, true, "#"), "'#'");
        assert_eq!(quoted(BashQuoter::value, true, "'"), r"\'");
        assert_eq!(quoted(BashQuoter::word, true, "'"), r"\'");
    }

    #[test]
    fn characters_that_cannot_be_printed_are_numbers() {
        assert_eq!(
            quoted(BashQuoter::backslash, true, "é\u{1}\t'"),
            r"$'é\001\t\''"
        );
        assert_eq!(quoted(BashQuoter::double, false, "é"), r"$'\303\251'");
        assert_eq!(quoted(BashQuoter::value, true, "é"), "'é'");
    }
}
