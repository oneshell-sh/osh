//! Auxiliary helpers for canonical Zsh function formatting: name quoting, words,
//! assignments, redirections, here-documents, and `[[ ... ]]` conditional expressions.

use osh_core::{Interner, SmallBytes, Span};
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignTarget, CondExpr, CondId, HereDocBody, HirUnit, OpenMode,
    RedirFd, RedirId, RedirKind, WordId, WordPart,
};
use osh_state::ShellState;

pub(super) struct PendingHdoc {
    pub(super) delim: Vec<u8>,
    pub(super) body: Vec<u8>,
}

pub(super) struct ZshFormatter<'a> {
    pub(super) unit: &'a HirUnit,
    pub(super) interner: &'a Interner,
    pub(super) indent: &'a [u8],
    pub(super) pending_heredocs: Vec<PendingHdoc>,
}

pub(super) fn make_indent(tab_spaces: Option<usize>) -> Vec<u8> {
    match tab_spaces {
        Some(n) => vec![b' '; n],
        None => vec![b'\t'],
    }
}

/// Formats a function name using Zsh's `$'...'` nice-quoting when it contains control bytes
/// or non-ASCII bytes in a non-UTF-8 locale (e.g. `LC_ALL=C`).
pub(super) fn format_func_name(name: &[u8], state: &ShellState, out: &mut Vec<u8>) {
    let utf8 = crate::util::is_utf8_locale(state);
    let needs_dollar_quote = name.iter().any(|&b| b < 0x20 || b == 0x7f)
        || (!utf8 && name.iter().any(|&b| b >= 0x80))
        || (utf8 && std::str::from_utf8(name).is_err());
    if !needs_dollar_quote {
        out.extend_from_slice(name);
        return;
    }
    out.extend_from_slice(b"$'");
    for &b in name {
        if b >= 0x80 && !utf8 {
            out.extend_from_slice(b"\\M-");
            push_nice_ascii(b & 0x7f, out);
        } else if b >= 0x80 {
            out.push(b);
        } else {
            push_nice_ascii(b, out);
        }
    }
    out.push(b'\'');
}

fn push_nice_ascii(b: u8, out: &mut Vec<u8>) {
    match b {
        b'\'' => out.extend_from_slice(b"\\'"),
        b'\\' => out.extend_from_slice(b"\\\\"),
        0x00..=0x1f => {
            out.extend_from_slice(b"\\C-");
            out.push(b + b'@');
        }
        0x7f => out.extend_from_slice(b"\\C-?"),
        _ => out.push(b),
    }
}

impl ZshFormatter<'_> {
    pub(super) fn push_indent(&self, out: &mut Vec<u8>, depth: usize) {
        for _ in 0..depth {
            out.extend_from_slice(self.indent);
        }
    }

    pub(super) fn flush_heredocs(&mut self, out: &mut Vec<u8>) {
        if self.pending_heredocs.is_empty() {
            return;
        }
        let queued = std::mem::take(&mut self.pending_heredocs);
        for hdoc in queued {
            out.push(b'\n');
            out.extend_from_slice(&hdoc.body);
            if !hdoc.body.is_empty() && !hdoc.body.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(&hdoc.delim);
        }
    }

    pub(super) fn fmt_word(&self, wid: WordId, out: &mut Vec<u8>) {
        if let Some((word, span)) = self.unit.word(wid) {
            if let Some(slice) = self.unit.source_slice(*span)
                && !slice.is_empty()
            {
                out.extend_from_slice(slice);
                return;
            }
            for part in &word.parts {
                if let WordPart::Literal { bytes, .. } = part {
                    out.extend_from_slice(bytes.as_bytes());
                }
            }
        }
    }

    pub(super) fn fmt_assign(&self, assign: &osh_hir::Assignment, out: &mut Vec<u8>) {
        match &assign.target {
            AssignTarget::Var(sym) => {
                if let Some(name) = self.interner.try_resolve(*sym) {
                    out.extend_from_slice(name);
                }
            }
            AssignTarget::Subscript { var, index } => {
                if let Some(name) = self.interner.try_resolve(*var) {
                    out.extend_from_slice(name);
                }
                out.push(b'[');
                self.fmt_word(*index, out);
                out.push(b']');
            }
        }
        out.extend_from_slice(if assign.append { b"+=" } else { b"=" });
        match &assign.rhs {
            AssignRhs::Scalar(w) => self.fmt_word(*w, out),
            AssignRhs::Array(items) => {
                out.push(b'(');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(b' ');
                    }
                    match item {
                        ArrayInitItem::Value(w) => self.fmt_word(*w, out),
                        ArrayInitItem::Keyed { key, value, append } => {
                            out.push(b'[');
                            self.fmt_word(*key, out);
                            out.extend_from_slice(if *append { b"]+=".as_slice() } else { b"]=" });
                            self.fmt_word(*value, out);
                        }
                    }
                }
                out.push(b')');
            }
        }
    }

    pub(super) fn fmt_redirs(&mut self, redirs: &[RedirId], out: &mut Vec<u8>) {
        for &rid in redirs {
            let Some((redir, rspan)) = self.unit.redir(rid) else {
                continue;
            };
            if !out.is_empty() && !out.ends_with(b" ") && !out.ends_with(b"\n") {
                out.push(b' ');
            }
            match redir.fd {
                RedirFd::Default => {}
                RedirFd::Explicit(fd) => {
                    out.extend_from_slice(fd.as_raw().to_string().as_bytes());
                }
                RedirFd::VarAlloc(sym) => {
                    out.push(b'{');
                    if let Some(n) = self.interner.try_resolve(sym) {
                        out.extend_from_slice(n);
                    }
                    out.push(b'}');
                }
            }
            match &redir.kind {
                RedirKind::File { mode, target } => {
                    let op = match mode {
                        OpenMode::Read => b"< ".as_slice(),
                        OpenMode::Write => b"> ".as_slice(),
                        OpenMode::WriteClobber => b">! ".as_slice(),
                        OpenMode::Append => b">> ".as_slice(),
                        OpenMode::AppendClobber => b">>! ".as_slice(),
                        OpenMode::ReadWrite => b"<> ".as_slice(),
                    };
                    out.extend_from_slice(op);
                    self.fmt_word(*target, out);
                }
                RedirKind::Dup { target, move_fd } => {
                    let op = self.unit.source_slice(*rspan).unwrap_or(b">&");
                    out.extend_from_slice(op);
                    self.fmt_word(*target, out);
                    if *move_fd && !out.ends_with(b"-") {
                        out.push(b'-');
                    }
                }
                RedirKind::Close => {
                    let op = self.unit.source_slice(*rspan).unwrap_or(b">&-");
                    out.extend_from_slice(op);
                    if !op.ends_with(b"-") {
                        out.push(b'-');
                    }
                }
                RedirKind::BothOut {
                    append,
                    clobber,
                    target,
                } => {
                    let op = match (*append, *clobber) {
                        (false, false) => b"&> ".as_slice(),
                        (false, true) => b"&>! ".as_slice(),
                        (true, false) => b"&>> ".as_slice(),
                        (true, true) => b"&>>! ".as_slice(),
                    };
                    out.extend_from_slice(op);
                    self.fmt_word(*target, out);
                }
                RedirKind::HereDoc {
                    body, delimiter, ..
                } => {
                    let delim = if !delimiter.is_empty() {
                        delimiter.as_bytes().to_vec()
                    } else {
                        self.extract_heredoc_delim(*rspan)
                    };
                    out.extend_from_slice(b"<<");
                    out.extend_from_slice(&delim);
                    let body_bytes = self.extract_heredoc_body(body);
                    self.pending_heredocs.push(PendingHdoc {
                        delim,
                        body: body_bytes,
                    });
                }
                RedirKind::HereString(w) => {
                    out.extend_from_slice(b"<<< ");
                    self.fmt_word(*w, out);
                }
            }
        }
    }

    fn extract_heredoc_delim(&self, op_span: Span) -> Vec<u8> {
        let Some(src) = self.unit.source.as_ref().map(SmallBytes::as_bytes) else {
            return b"EOF".to_vec();
        };
        let base = self.unit.source_byte_base as usize;
        let Some(mut pos) = (op_span.end as usize).checked_sub(base) else {
            return b"EOF".to_vec();
        };
        while pos < src.len() && matches!(src[pos], b' ' | b'\t') {
            pos += 1;
        }
        let start = pos;
        let (mut in_single, mut in_double) = (false, false);
        while pos < src.len() {
            let b = src[pos];
            if in_single {
                in_single = b != b'\'';
                pos += 1;
            } else if in_double {
                if b == b'\\' && pos + 1 < src.len() {
                    pos += 2;
                    continue;
                }
                in_double = b != b'"';
                pos += 1;
            } else {
                match b {
                    b'\'' => {
                        in_single = true;
                        pos += 1;
                    }
                    b'"' => {
                        in_double = true;
                        pos += 1;
                    }
                    b'\\' if pos + 1 < src.len() => pos += 2,
                    b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b'<' | b'>' | b'('
                    | b')' | b'}' => break,
                    _ => pos += 1,
                }
            }
        }
        if pos > start {
            src[start..pos].to_vec()
        } else {
            b"EOF".to_vec()
        }
    }

    fn extract_heredoc_body(&self, body: &HereDocBody) -> Vec<u8> {
        match body {
            HereDocBody::Literal(b) => b.as_bytes().to_vec(),
            HereDocBody::Expanded(wid) => {
                let mut buf = Vec::new();
                if let Some((word, _)) = self.unit.word(*wid) {
                    for part in &word.parts {
                        if let WordPart::Literal { bytes, .. } = part {
                            buf.extend_from_slice(bytes.as_bytes());
                        }
                    }
                }
                buf
            }
        }
    }

    pub(super) fn fmt_cond(&self, cid: CondId, out: &mut Vec<u8>) {
        let Some((expr, _)) = self.unit.cond(cid) else {
            return;
        };
        match expr {
            CondExpr::WordNonEmpty(w) => self.fmt_word(*w, out),
            CondExpr::Unary { op, arg } => {
                out.extend_from_slice(op.as_bytes());
                out.push(b' ');
                self.fmt_word(*arg, out);
            }
            CondExpr::Binary { op, lhs, rhs } => {
                self.fmt_word(*lhs, out);
                out.push(b' ');
                out.extend_from_slice(op.as_bytes());
                out.push(b' ');
                self.fmt_word(*rhs, out);
            }
            CondExpr::Not(inner) => {
                out.extend_from_slice(b"! ");
                let need_paren = matches!(
                    self.unit.cond(*inner),
                    Some((CondExpr::And(_, _) | CondExpr::Or(_, _), _))
                );
                if need_paren {
                    out.extend_from_slice(b"( ");
                }
                self.fmt_cond(*inner, out);
                if need_paren {
                    out.extend_from_slice(b" )");
                }
            }
            CondExpr::And(l, r) => {
                for (i, sub) in [l, r].into_iter().enumerate() {
                    if i > 0 {
                        out.extend_from_slice(b" && ");
                    }
                    let paren = matches!(self.unit.cond(*sub), Some((CondExpr::Or(_, _), _)));
                    if paren {
                        out.extend_from_slice(b"( ");
                    }
                    self.fmt_cond(*sub, out);
                    if paren {
                        out.extend_from_slice(b" )");
                    }
                }
            }
            CondExpr::Or(l, r) => {
                self.fmt_cond(*l, out);
                out.extend_from_slice(b" || ");
                self.fmt_cond(*r, out);
            }
        }
    }
}
