//! `$name[sub]` under `KSH_ARRAYS`, where the subscript is ordinary text after the parameter.

use osh_core::SmallBytes;
use osh_hir::{ArithExpr, HirUnit, ParamExpand, ParamTarget, Subscript};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::{Segment, WordFragment, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

pub(super) fn has_unbraced_subscript(param: &ParamExpand) -> bool {
    param.subscript.is_some() && param.bare_subscript
}

pub(super) fn split_unbraced_ksh_subscripts<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    param: &ParamExpand,
) -> Result<(ParamExpand, SmallBytes), VmError> {
    let mut subs = Vec::new();
    let mut cur = param;
    while let Some(ref sub) = cur.subscript
        && cur.bare_subscript
    {
        subs.push(sub);
        match &cur.target {
            ParamTarget::Nested(inner) if has_unbraced_subscript(inner) => cur = inner,
            _ => break,
        }
    }
    subs.reverse();
    let mut base = cur.clone();
    base.subscript = None;
    base.bare_subscript = false;
    let mut out = Vec::new();
    for sub in subs {
        out.push(b'[');
        match sub {
            Subscript::At => out.push(b'@'),
            Subscript::Star => out.push(b'*'),
            Subscript::Index(aid) => match unit.arith(*aid).map(|(e, _)| e) {
                Some(ArithExpr::Int(n)) => out.extend_from_slice(n.to_string().as_bytes()),
                Some(ArithExpr::Var(sym)) => {
                    out.extend_from_slice(ctx.state.interner.try_resolve(*sym).unwrap_or(b""));
                }
                Some(ArithExpr::LeadingZeroInt(r)) => out.extend_from_slice(r.as_bytes()),
                _ => {}
            },
            Subscript::IndexOrKey { key, .. }
            | Subscript::Key(key)
            | Subscript::Slice {
                raw_key: Some(key), ..
            } => out.extend_from_slice(expand_word_scalar(ctx, unit, *key)?.as_bytes()),
            Subscript::Slice { raw_key: None, .. } | Subscript::Fish(_) => {}
        }
        out.push(b']');
    }
    Ok((base, SmallBytes::from(out)))
}

pub(super) fn append_ksh_suffix(base: WordFragment, suf: Segment) -> WordFragment {
    match base {
        WordFragment::Single(mut segs) => {
            segs.push(suf);
            WordFragment::Single(segs)
        }
        WordFragment::Splice(mut items) => match items.last_mut() {
            Some(last) => {
                last.push(suf);
                WordFragment::Splice(items)
            }
            None => WordFragment::Single(vec![suf]),
        },
        WordFragment::Cartesian {
            items,
            empty_annihilates,
        } if items.is_empty() && !empty_annihilates => WordFragment::Single(vec![suf]),
        WordFragment::Cartesian {
            mut items,
            empty_annihilates,
        } => {
            items.iter_mut().for_each(|item| item.push(suf.clone()));
            WordFragment::Cartesian {
                items,
                empty_annihilates,
            }
        }
    }
}
