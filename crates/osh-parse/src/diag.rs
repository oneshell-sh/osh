//! Dialect-specific formatting for parse diagnostics and warnings.

use osh_core::DialectId;

use crate::{Diagnostic, DiagnosticDetail, DiagnosticKind, OpenHereDoc};

/// Origin of the shell source text being parsed, controlling error prefixes.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ParseOrigin {
    /// Text supplied via `-c`.
    CommandString,
    /// Text read from stdin or a script file.
    Stdin,
    /// Text evaluated via `eval` or internal runtime evaluation.
    Eval,
}

/// Runtime context needed to format parse diagnostics without coupling `osh-parse` to `osh-state`.
#[derive(Copy, Clone, Debug)]
pub struct DiagContext<'a> {
    /// Active dialect.
    pub dialect: DialectId,
    /// Shell `argv[0]` bytes (used for Zsh error prefixes).
    pub arg0: &'a [u8],
    /// Label used in Bash/POSIX diagnostics (e.g. script path or shell name).
    pub sh_diag_label: &'a [u8],
    /// Whether the shell is interactive.
    pub interactive: bool,
    /// Base line offset of the source text (0-indexed; first line is `1 + text_line_base`).
    pub text_line_base: u32,
    /// Whether Zsh `EVAL_LINENO` is active.
    pub eval_lineno: bool,
    /// Whether the innermost eval context frame is `"eval"`.
    pub in_eval_frame: bool,
    /// Whether the active script name is `"(eval)"`.
    pub script_is_eval: bool,
    /// Whether Bash `shopt -s gnu_errfmt` compact `file:line:` diagnostics are active.
    pub gnu_errfmt: bool,
}

/// Formats a parse diagnostic for user-facing stderr output.
#[must_use]
pub fn format_parse_diag(
    ctx: DiagContext<'_>,
    source: &[u8],
    diag: &Diagnostic,
    origin: ParseOrigin,
) -> String {
    let raw = format_diag_for_dialect(ctx.dialect, diag);
    if ctx.dialect.caps().diag_style == osh_core::DiagStyle::PosixBash {
        return raw;
    }
    let use_end = origin != ParseOrigin::Eval
        && (diag.span.end as usize) == source.len()
        && matches!(diag.kind, DiagnosticKind::Unclosed(_));
    let offset = (if use_end {
        diag.span.end
    } else {
        diag.span.start
    }) as usize;
    let line = 1 + source[..offset.min(source.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count();

    let in_eval =
        origin == ParseOrigin::Eval && ctx.eval_lineno && (ctx.in_eval_frame || ctx.script_is_eval);
    if in_eval {
        return prefix_diag_lines(&raw, &format!("(eval):{line}: "));
    }
    let prog = diag_prog_name(ctx.arg0);
    match origin {
        ParseOrigin::CommandString => prefix_diag_lines(&raw, &format!("{prog}:{line}: ")),
        ParseOrigin::Stdin => prefix_diag_lines(&raw, &format!("{prog}: ")),
        ParseOrigin::Eval => raw,
    }
}

fn diag_prog_name(raw: &[u8]) -> String {
    let base = raw.rsplit(|&b| b == b'/').next().unwrap_or(raw);
    let clean = base.strip_prefix(b"-").unwrap_or(base);
    if clean.is_empty() {
        "osh".to_owned()
    } else {
        String::from_utf8_lossy(clean).into_owned()
    }
}

fn prefix_diag_lines(raw: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(raw.len() + prefix.len());
    for (idx, part) in raw.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let clean = part.strip_prefix("osh: ").unwrap_or(part);
        out.push_str(prefix);
        out.push_str(clean);
    }
    out
}

fn format_diag_for_dialect(dialect: DialectId, diag: &Diagnostic) -> String {
    if dialect.caps().diag_style == osh_core::DiagStyle::PosixBash {
        return diag.to_string();
    }
    zsh_unclosed_message(diag).unwrap_or_else(|| diag.message.clone())
}

/// Zsh's message for a quote or a command substitution that the text does not close.
#[must_use]
pub fn zsh_unclosed_message(diag: &Diagnostic) -> Option<String> {
    match diag.kind {
        DiagnosticKind::Unclosed(quote @ (b'\'' | b'"' | b'`')) => {
            Some(format!("unmatched {}", char::from(quote)))
        }
        DiagnosticKind::Unclosed(_) => Some(diag.message.clone()),
        _ => None,
    }
}

/// Formats a syntax error the way Bash does: the unexpected token and the line it is in, or what
/// was still open at the end of the text.
#[must_use]
pub fn format_sh_syntax_error(
    ctx: DiagContext<'_>,
    source: &[u8],
    diag: &Diagnostic,
    origin: ParseOrigin,
) -> Vec<u8> {
    let start = (diag.span.start as usize).min(source.len());
    let end = (diag.span.end as usize).clamp(start, source.len());
    let newlines = |bytes: &[u8]| bytes.iter().filter(|&&b| b == b'\n').count() as u32;
    let first_line = 1 + ctx.text_line_base;
    let in_eval = origin == ParseOrigin::Eval && ctx.in_eval_frame;
    let mut label = ctx.sh_diag_label.to_vec();
    match origin {
        ParseOrigin::CommandString => label.extend_from_slice(b": -c"),
        ParseOrigin::Eval if in_eval => label.extend_from_slice(b": eval"),
        _ => {}
    }
    let mut out = Vec::new();
    let mut report = |line: u32, parts: &[&[u8]]| {
        out.extend_from_slice(&label);
        if !ctx.interactive {
            if ctx.gnu_errfmt {
                out.extend_from_slice(format!(":{line}").as_bytes());
            } else {
                out.extend_from_slice(format!(": line {line}").as_bytes());
            }
        }
        out.extend_from_slice(b": ");
        for part in parts {
            out.extend_from_slice(part);
        }
        out.push(b'\n');
    };
    if let DiagnosticDetail::Cond {
        message,
        near,
        open_offset,
    } = &diag.detail
    {
        let line = first_line + newlines(&source[..start]);
        report(line, &[message.as_bytes()]);
        if let Some(tok) = near {
            report(line, &[b"syntax error near `", tok.as_bytes(), b"'"]);
            let line_start = source[..start]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |p| p + 1);
            let line_end = source[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(source.len(), |p| start + p);
            report(line, &[b"`", &source[line_start..line_end], b"'"]);
        }
        if let Some(open_off) = open_offset {
            let eof_line = first_line + newlines(source) + u32::from(!source.ends_with(b"\n"));
            let open_line =
                first_line + newlines(&source[..(*open_off as usize).min(source.len())]);
            report(
                eof_line,
                &[
                    b"syntax error: unexpected end of file from `[[' command on line ",
                    open_line.to_string().as_bytes(),
                ],
            );
        }
        return out;
    }
    if matches!(diag.detail, DiagnosticDetail::HereDocLimit) {
        let line = first_line + newlines(&source[..start]);
        report(line, &[b"maximum here-document count exceeded"]);
        return out;
    }
    if matches!(
        diag.detail,
        DiagnosticDetail::ArithForRequired | DiagnosticDetail::ArithForSemiUnexpected
    ) {
        let line = first_line + newlines(&source[..start]);
        let msg = if matches!(diag.detail, DiagnosticDetail::ArithForRequired) {
            b"syntax error: arithmetic expression required".as_slice()
        } else {
            b"syntax error: `;' unexpected".as_slice()
        };
        report(line, &[msg]);
        report(line, &[b"syntax error: `", &source[start..end], b"'"]);
        return out;
    }
    if let DiagnosticKind::Unclosed(close) = diag.kind {
        let eval_bump = u32::from(in_eval);
        let line = first_line + newlines(&source[..start]) + eval_bump;
        let what = b"unexpected EOF while looking for matching `";
        report(line, &[what, &[close], b"'"]);
        return out;
    }
    if source[start..].iter().all(u8::is_ascii_whitespace) && !source[start..].starts_with(b"\n") {
        let open_line = u32::from(!source.ends_with(b"\n"));
        let trailing_bs = u32::from(in_eval && ends_with_unescaped_backslash(&source[..start]));
        let line = first_line + newlines(source) + open_line + trailing_bs;
        if let DiagnosticDetail::OpenCommand {
            keyword,
            open_offset,
        } = diag.detail
        {
            let k_line = first_line + newlines(&source[..(open_offset as usize).min(source.len())]);
            report(
                line,
                &[
                    b"syntax error: unexpected end of file from `",
                    keyword.as_bytes(),
                    b"' command on line ",
                    k_line.to_string().as_bytes(),
                ],
            );
        } else {
            report(line, &[b"syntax error: unexpected end of file"]);
        }
        return out;
    }
    let line = first_line + newlines(&source[..start]);
    let token: &[u8] = match &source[start..end] {
        b"" | b"\n" => b"newline",
        token => token,
    };
    if let DiagnosticDetail::WhileLookingFor(close) = diag.detail {
        report(
            line,
            &[
                b"syntax error near unexpected token `",
                token,
                b"' while looking for matching `",
                &[close],
                b"'",
            ],
        );
    } else {
        report(
            line,
            &[b"syntax error near unexpected token `", token, b"'"],
        );
    }
    let line_start = source[..start]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |p| p + 1);
    let line_end = source[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(source.len(), |p| start + p);
    report(line, &[b"`", &source[line_start..line_end], b"'"]);
    out
}

/// Bash's warning about a here-document that only ends with the text.
#[must_use]
pub fn format_open_heredoc_warning(
    ctx: DiagContext<'_>,
    source: &[u8],
    open: &OpenHereDoc,
) -> Vec<u8> {
    let line_of = |end: usize| {
        let text = &source[..end];
        let text = text.strip_suffix(b"\n").unwrap_or(text);
        1 + ctx.text_line_base + text.iter().filter(|&&b| b == b'\n').count() as u32
    };
    let mut out = ctx.sh_diag_label.to_vec();
    if !ctx.interactive {
        let line = line_of(open.end.unwrap_or(source.len()));
        if ctx.gnu_errfmt {
            out.extend_from_slice(format!(":{line}").as_bytes());
        } else {
            out.extend_from_slice(format!(": line {line}").as_bytes());
        }
    }
    out.extend_from_slice(
        format!(
            ": warning: here-document at line {} delimited by end-of-file (wanted `",
            line_of(open.start)
        )
        .as_bytes(),
    );
    out.extend_from_slice(open.delimiter.as_bytes());
    out.extend_from_slice(b"')\n");
    out
}

/// Bash's warning when `)` closes `$(...)` with unterminated here-documents inside it.
#[must_use]
pub fn format_comsub_heredoc_warning(
    ctx: DiagContext<'_>,
    source: &[u8],
    pos: usize,
    count: usize,
) -> Vec<u8> {
    let line = 1
        + ctx.text_line_base
        + source[..pos.min(source.len())]
            .iter()
            .filter(|&&b| b == b'\n')
            .count() as u32;
    let mut out = ctx.sh_diag_label.to_vec();
    if !ctx.interactive {
        if ctx.gnu_errfmt {
            out.extend_from_slice(format!(":{line}").as_bytes());
        } else {
            out.extend_from_slice(format!(": line {line}").as_bytes());
        }
    }
    let plural = if count == 1 { "" } else { "s" };
    out.extend_from_slice(
        format!(": warning: command substitution: {count} unterminated here-document{plural}\n")
            .as_bytes(),
    );
    out
}

fn ends_with_unescaped_backslash(bytes: &[u8]) -> bool {
    let trailing = bytes.iter().rev().take_while(|&&b| b == b'\\').count();
    trailing % 2 == 1
}
