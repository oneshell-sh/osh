use super::{Within, is_ident_cont, is_ident_start};

pub(crate) fn param_inner_within(
    zsh: bool,
    within: Within,
    posix: bool,
    peek: impl Fn(usize) -> Option<u8>,
) -> Within {
    let is_command = matches!(peek(0), Some(b' ' | b'\t' | b'\n' | b'\r' | b'|'));
    if is_command {
        return Within::Plain;
    }
    if within != Within::Double {
        return within;
    }
    if zsh {
        return Within::DoubleParam;
    }
    if !posix {
        return Within::Plain;
    }
    let is_param_start = |b: u8| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'$' | b'@' | b'*' | b'#' | b'?' | b'-' | b'!')
    };
    let mut pos = 0usize;
    if let Some(first @ (b'#' | b'!')) = peek(0)
        && let Some(second) = peek(1)
        && is_param_start(second)
    {
        let is_op_after = matches!(
            second,
            b'-' | b'+' | b'=' | b'?' | b':' | b'#' | b'%' | b'/'
        ) && !((first == b'#' && matches!(second, b'#' | b'?' | b'-')
            || first == b'!' && matches!(second, b'#' | b'?'))
            && peek(2) == Some(b'}'));
        if !is_op_after {
            pos = 1;
        }
    }
    match peek(pos) {
        Some(b) if is_ident_start(b) => {
            pos += 1;
            while peek(pos).is_some_and(is_ident_cont) {
                pos += 1;
            }
        }
        Some(b) if b.is_ascii_digit() => {
            pos += 1;
            while peek(pos).is_some_and(|c| c.is_ascii_digit()) {
                pos += 1;
            }
        }
        Some(b) if is_param_start(b) => pos += 1,
        _ => return Within::DoubleParam,
    }
    if peek(pos) == Some(b'[') {
        pos = skip_bracket_peek(&peek, pos);
    }
    if matches!(peek(pos), Some(b'#' | b'%' | b'/' | b'^' | b',')) {
        Within::Plain
    } else {
        Within::DoubleParam
    }
}

fn skip_bracket_peek(peek: &impl Fn(usize) -> Option<u8>, start: usize) -> usize {
    let mut i = start + 1;
    let mut depth = 1usize;
    while let Some(b) = peek(i) {
        match b {
            b'\\' => i += 2,
            b'\'' => {
                i += 1;
                while let Some(c) = peek(i) {
                    i += 1;
                    if c == b'\'' {
                        break;
                    }
                }
            }
            b'"' => {
                i += 1;
                while let Some(c) = peek(i) {
                    if c == b'\\' {
                        i += 2;
                    } else if c == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    i
}
