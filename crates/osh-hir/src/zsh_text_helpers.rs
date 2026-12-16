use crate::stmt::{ArrayInitItem, AssignRhs, Assignment, HirUnit};
use crate::word::SpecialParam;

pub(crate) fn special_param_byte(sp: SpecialParam) -> u8 {
    match sp {
        SpecialParam::AllAt => b'@',
        SpecialParam::AllStar => b'*',
        SpecialParam::ArgCount => b'#',
        SpecialParam::Status => b'?',
        SpecialParam::Flags => b'-',
        SpecialParam::Pid => b'$',
        SpecialParam::LastBgPid => b'!',
        SpecialParam::Arg0 => b'0',
        SpecialParam::LastArg => b'_',
    }
}

pub(crate) fn is_decl_kw(s: &[u8]) -> bool {
    matches!(
        s,
        b"typeset"
            | b"local"
            | b"private"
            | b"declare"
            | b"export"
            | b"readonly"
            | b"integer"
            | b"float"
    )
}

pub(crate) fn assign_source_start(unit: &HirUnit, assign: &Assignment) -> u32 {
    match &assign.rhs {
        AssignRhs::Scalar(w) => unit.word(*w).map_or(u32::MAX, |(_, s)| s.start),
        AssignRhs::Array(items) => items
            .first()
            .and_then(|it| {
                unit.word(match it {
                    ArrayInitItem::Value(w) | ArrayInitItem::Keyed { key: w, .. } => *w,
                })
            })
            .map_or(u32::MAX, |(_, s)| s.start),
    }
}

pub(crate) fn strip_simple_quotes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\' {
            out.extend(raw.get(i + 1).copied());
            i += 2;
        } else {
            if !matches!(raw[i], b'\'' | b'"') {
                out.push(raw[i]);
            }
            i += 1;
        }
    }
    out
}
