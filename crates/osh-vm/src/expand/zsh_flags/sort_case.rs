//! Locale-aware Zsh flag sorting (`(o)`/`(O)`/`(i)`/`(n)`/`(-)`), case transforms, and `(t)` type labels.

use osh_core::SmallBytes;
use osh_hir::SortFlag;
use osh_state::{Value, VarFlags};
use osh_sys::{CollateLocale, OsWorld};

use crate::expand::locale::{StrIndexing, effective_lc_collate};
use crate::expand::modifiers::{natural_cmp, natural_cmp_ci, natural_cmp_signed};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

pub(super) fn sort_zsh_elements<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    elems: &mut [SmallBytes],
    sort: SortFlag,
    indexing: &StrIndexing,
) {
    if sort.by_index {
        if sort.descending {
            elems.reverse();
        }
        return;
    }
    let (ci, num, signed) = (sort.ignore_case, sort.numeric, sort.signed);
    if !num && !signed && !ci {
        let lc = effective_lc_collate(ctx.state);
        let collate = CollateLocale::new(lc.as_ref().map(SmallBytes::as_bytes));
        if sort.descending {
            collate.sort_by_bytes_desc(elems, SmallBytes::as_bytes);
        } else {
            collate.sort_by_bytes(elems, SmallBytes::as_bytes);
        }
        return;
    }
    let collate = (!num && !signed).then(|| {
        let lc = effective_lc_collate(ctx.state);
        CollateLocale::new(lc.as_ref().map(SmallBytes::as_bytes))
    });
    elems.sort_by(|a, b| {
        let ord = if signed {
            natural_cmp_signed(a.as_bytes(), b.as_bytes(), ci)
        } else if num {
            if ci {
                natural_cmp_ci(a.as_bytes(), b.as_bytes())
            } else {
                natural_cmp(a.as_bytes(), b.as_bytes())
            }
        } else if ci {
            let la = to_lower_bytes(a.clone(), indexing);
            let lb = to_lower_bytes(b.clone(), indexing);
            collate.as_ref().map_or_else(
                || la.cmp(&lb),
                |c| c.cmp_bytes(la.as_bytes(), lb.as_bytes()),
            )
        } else {
            collate
                .as_ref()
                .map_or_else(|| a.cmp(b), |c| c.cmp_bytes(a.as_bytes(), b.as_bytes()))
        };
        if sort.descending { ord.reverse() } else { ord }
    });
}

pub(crate) fn to_upper_bytes(s: SmallBytes, indexing: &StrIndexing) -> SmallBytes {
    if indexing.is_utf8()
        && let Ok(text) = s.as_str()
    {
        return SmallBytes::from(text.to_uppercase());
    }
    let mut v = s.as_bytes().to_vec();
    v.make_ascii_uppercase();
    SmallBytes::from(v)
}

pub(crate) fn to_lower_bytes(s: SmallBytes, indexing: &StrIndexing) -> SmallBytes {
    if indexing.is_utf8()
        && let Ok(text) = s.as_str()
    {
        return SmallBytes::from(text.to_lowercase());
    }
    let mut v = s.as_bytes().to_vec();
    v.make_ascii_lowercase();
    SmallBytes::from(v)
}

pub(super) fn capitalize_bytes(s: SmallBytes, indexing: &StrIndexing) -> SmallBytes {
    if indexing.is_utf8()
        && let Ok(text) = s.as_str()
    {
        let mut out = String::with_capacity(text.len());
        let mut new_word = true;
        for ch in text.chars() {
            if ch.is_alphanumeric() {
                if new_word {
                    for u in ch.to_uppercase() {
                        out.push(u);
                    }
                    new_word = false;
                } else {
                    for l in ch.to_lowercase() {
                        out.push(l);
                    }
                }
            } else {
                out.push(ch);
                new_word = true;
            }
        }
        return SmallBytes::from(out);
    }
    let mut out = Vec::with_capacity(s.len());
    let mut new_word = true;
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() {
            if new_word {
                out.push(b.to_ascii_uppercase());
                new_word = false;
            } else {
                out.push(b.to_ascii_lowercase());
            }
        } else {
            out.push(b);
            new_word = true;
        }
    }
    SmallBytes::from(out)
}

pub(crate) fn describe_param_type(val: &Value, flags: VarFlags, is_tied: bool) -> SmallBytes {
    let mut parts: Vec<&str> = Vec::new();
    parts.push(match val {
        Value::Integer(_) => "integer",
        Value::Float(_) => "float",
        Value::DenseArray(_) | Value::SparseArray(_) => "array",
        Value::AssocArray(_) => "association",
        Value::Scalar(_) => {
            if flags.contains(VarFlags::INTEGER) {
                "integer"
            } else if flags.contains(VarFlags::FLOAT) {
                "float"
            } else if flags.contains(VarFlags::ASSOC) {
                "association"
            } else if flags.contains(VarFlags::ARRAY) {
                "array"
            } else {
                "scalar"
            }
        }
    });
    if flags.contains(VarFlags::LOCAL) {
        parts.push("local");
    }
    if flags.contains(VarFlags::READONLY) {
        parts.push("readonly");
    }
    if is_tied {
        parts.push("tied");
    }
    if flags.contains(VarFlags::EXPORT) {
        parts.push("export");
    }
    if flags.contains(VarFlags::UNIQUE) {
        parts.push("unique");
    }
    if flags.contains(VarFlags::HIDE_SPECIAL) {
        parts.push("hide");
    }
    if flags.contains(VarFlags::HIDE) {
        parts.push("hideval");
    }
    if flags.contains(VarFlags::SPECIAL) {
        parts.push("special");
    }
    if flags.contains(VarFlags::TAGGED) {
        parts.push("tag");
    }
    SmallBytes::from(parts.join("-"))
}
