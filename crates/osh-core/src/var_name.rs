//! Text forms of variable names.

/// Splits `name[subscript]`, the form in which builtins and assignments name an array element.
///
/// Returns `None` if `text` has no subscript or does not end with it. The name may be anything;
/// callers check it against the identifiers their dialect allows.
#[must_use]
pub fn split_subscript(text: &[u8]) -> Option<(&[u8], &[u8])> {
    let body = text.strip_suffix(b"]")?;
    let open = body.iter().position(|&b| b == b'[')?;
    Some((&body[..open], &body[open + 1..]))
}

#[cfg(test)]
mod tests {
    use super::split_subscript;

    #[test]
    fn splits_at_the_first_bracket() {
        let split = |text: &'static str| split_subscript(text.as_bytes());
        assert_eq!(split("a[1]"), Some((&b"a"[..], &b"1"[..])));
        assert_eq!(split("a[b[1]]"), Some((&b"a"[..], &b"b[1]"[..])));
        assert_eq!(split("a[]"), Some((&b"a"[..], &b""[..])));
        for text in ["a", "a[1", "a[1]x", "a]", "]", ""] {
            assert_eq!(split(text), None, "{text}");
        }
    }
}
