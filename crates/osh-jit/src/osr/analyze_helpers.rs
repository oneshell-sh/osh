//! Small questions about words, parameters, and names that native code analysis asks.

use crate::mir::CompiledPattern;
use osh_core::SmallBytes;
use osh_hir::{
    ArithId, GlobPart, HirUnit, ParamExpand, ParamOp, ParamTarget, WordId, WordPart,
    is_glob_meta_byte,
};

pub(super) fn is_flow_count_one(unit: &HirUnit, opt: Option<WordId>) -> bool {
    let Some(wid) = opt else {
        return true;
    };
    unit.word_literal(wid)
        .is_some_and(|text| parse_decimal_i64(text.as_bytes()) == Some(1))
}

pub(super) fn unwrap_single_part(parts: &[WordPart]) -> Option<&WordPart> {
    if parts.len() != 1 {
        return None;
    }
    match &parts[0] {
        WordPart::DoubleQuoted(inner) if inner.len() == 1 => Some(&inner[0]),
        other => Some(other),
    }
}

pub(super) fn unwrap_arith_word(unit: &HirUnit, wid: WordId) -> Option<ArithId> {
    match unwrap_single_part(&unit.word(wid)?.0.parts)? {
        WordPart::Arith(inner) => Some(*inner),
        _ => None,
    }
}

pub(super) fn has_no_param_mods(p: &ParamExpand) -> bool {
    has_no_param_mods_in(p, false)
}

pub(super) fn has_no_param_mods_in(p: &ParamExpand, allow_bare_subscript: bool) -> bool {
    !p.exists_test && has_no_value_mods_in(p, allow_bare_subscript)
}

/// Like [`has_no_param_mods_in`], but allows the `${+name}` test.
pub(super) fn has_no_value_mods_in(p: &ParamExpand, allow_bare_subscript: bool) -> bool {
    p.zsh_flags.is_none()
        && (allow_bare_subscript || !p.bare_subscript)
        && p.modifiers.is_empty()
        && p.split_override.is_none()
        && p.glob_override.is_none()
        && p.rc_expand_override.is_none()
}

pub(super) fn is_plain_named_param(p: &ParamExpand) -> bool {
    matches!(p.target, ParamTarget::Named(_))
        && p.subscript.is_none()
        && matches!(p.op, ParamOp::None)
        && has_no_param_mods(p)
}

pub(super) fn parse_decimal_i64(bytes: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(bytes).ok()?.trim();
    if s.is_empty() {
        return None;
    }
    s.parse::<i64>().ok()
}

pub(super) fn word_has_subscript_flags(unit: &HirUnit, wid: WordId) -> bool {
    let Some((word, _)) = unit.word(wid) else {
        return true;
    };
    matches!(
        word.parts.first(),
        Some(WordPart::Literal { bytes, quoted: false }) if bytes.as_bytes().starts_with(b"(")
    )
}

pub(super) fn extract_constant_pattern(unit: &HirUnit, word_id: WordId) -> Option<CompiledPattern> {
    let word = &unit.word(word_id)?.0;
    let mut raw = Vec::new();
    for part in &word.parts {
        match part {
            WordPart::Literal { bytes, quoted } => {
                if *quoted {
                    escape_glob_meta(bytes.as_bytes(), &mut raw);
                } else {
                    raw.extend_from_slice(bytes.as_bytes());
                }
            }
            WordPart::DoubleQuoted(inner) => {
                for sub in inner {
                    let WordPart::Literal { bytes, .. } = sub else {
                        return None;
                    };
                    escape_glob_meta(bytes.as_bytes(), &mut raw);
                }
            }
            WordPart::Glob(GlobPart::Star) => raw.push(b'*'),
            WordPart::Glob(GlobPart::Question) => raw.push(b'?'),
            _ => return None,
        }
    }
    Some(CompiledPattern::Glob(SmallBytes::from(raw)))
}

fn escape_glob_meta(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        if is_glob_meta_byte(b) {
            out.push(b'\\');
        }
        out.push(b);
    }
}

/// Returns `true` when `name` is a lazy/dynamic special parameter synthesized on demand
/// (matching `expand/lazy_params.rs` and `arith/parse.rs`), so native code must never treat an unmaterialized absence in `state.scopes` as `0` / `""`.
#[must_use]
pub(super) fn is_lazy_special_name(name: &[u8]) -> bool {
    matches!(
        name,
        b"0" | b"_"
            | b"OPTIND"
            | b"OPTARG"
            | b"ZSH_VERSION"
            | b"ZSH_PATCHLEVEL"
            | b"ZSH_NAME"
            | b"ZSH_ARGZERO"
            | b"OSTYPE"
            | b"MACHTYPE"
            | b"CPUTYPE"
            | b"VENDOR"
            | b"HOST"
            | b"USERNAME"
            | b"UID"
            | b"EUID"
            | b"GID"
            | b"EGID"
            | b"PPID"
            | b"TTY"
            | b"LINENO"
            | b"EPOCHSECONDS"
            | b"EPOCHREALTIME"
            | b"epochtime"
            | b"ZSH_EVAL_CONTEXT"
            | b"zsh_eval_context"
            | b"IFS"
            | b"SECONDS"
            | b"RANDOM"
            | b"ZSH_SUBSHELL"
            | b"PWD"
            | b"ERRNO"
            | b"FUNCNEST"
            | b"TRY_BLOCK_ERROR"
            | b"PIPESTATUS"
            | b"BASHPID"
            | b"BASH_SUBSHELL"
            | b"BASH_ARGV0"
            | b"BASH_ARGV"
            | b"BASH_ARGC"
            | b"BASH_MONOSECONDS"
            | b"BASH_ALIASES"
            | b"BASH_CMDS"
            | b"BASH_LINENO"
            | b"BASH_SOURCE"
            | b"BASHOPTS"
            | b"SHELLOPTS"
            | b"SRANDOM"
            | b"GROUPS"
            | b"DIRSTACK"
            | b"FUNCNAME"
            | b"pipestatus"
            | b"status"
            | b"sysparams"
            | b"modules"
            | b"widgets"
            | b"options"
            | b"functions"
            | b"functions_source"
            | b"funcstack"
            | b"functrace"
            | b"funcfiletrace"
            | b"funcsourcetrace"
            | b"parameters"
            | b"aliases"
            | b"galiases"
            | b"saliases"
            | b"dis_aliases"
            | b"dis_galiases"
            | b"dis_saliases"
            | b"dis_builtins"
            | b"dis_functions"
            | b"dis_reswords"
            | b"builtins"
            | b"reswords"
            | b"nameddirs"
            | b"userdirs"
            | b"langinfo"
            | b"dirstack"
            | b"argv"
            | b"ARGC"
            | b"path"
            | b"PATH"
            | b"fpath"
            | b"FPATH"
            | b"CDPATH"
            | b"MANPATH"
            | b"MAILPATH"
            | b"MODULE_PATH"
            | b"commands"
            | b"MATCH"
            | b"MBEGIN"
            | b"MEND"
            | b"match"
            | b"mbegin"
            | b"mend"
            | b"signals"
            | b"histwords"
            | b"historywords"
            | b"HISTCMD"
            | b"history"
    )
}
