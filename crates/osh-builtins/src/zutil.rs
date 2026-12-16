//! `zsh/zutil` module builtins: `zstyle`, `zparseopts`, `zformat`, and `zregexparse`.

mod zformat;
mod zparseopts;
mod zregexparse;

pub(crate) use zformat::builtin_zformat;
pub(crate) use zparseopts::builtin_zparseopts;
pub(crate) use zregexparse::builtin_zregexparse;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{is_valid_ident, quote_zsh_minimal, write_all_fd, write_stderr};

/// Internal sentinel prefix stored as element 0 of `ZStyleRule::values` for `zstyle -e`.
const ZSTYLE_EVAL_MARKER: &[u8] = b"\0__osh_zstyle_eval__";

const ZSTYLE_PATTERN_OPTS: PatternOpts = PatternOpts {
    extended_glob: true,
    ksh_glob: false,
    nocase: false,
};

/// `zstyle [-L | -d | -e | -s | -a | -b | -t | -T | -m | -g] ...`
pub(crate) fn builtin_zstyle<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.modules.load("zsh/zutil");
    let Some(first) = args.first() else {
        return list_zstyles_pretty(state, world);
    };
    let flag = first.as_bytes();
    match flag {
        b"-L" => list_zstyles_commands(&args[1..], state, world),
        b"-d" => {
            delete_zstyles(&args[1..], state);
            Ok(ExitStatus::SUCCESS)
        }
        b"-e" => define_zstyle(&args[1..], true, state, world),
        b"-s" => lookup_zstyle_scalar(&args[1..], state, world, host),
        b"-a" => lookup_zstyle_array(&args[1..], state, world, host),
        b"-b" => lookup_zstyle_bool(&args[1..], state, world, host),
        b"-t" => test_zstyle(&args[1..], false, state, world, host),
        b"-T" => test_zstyle(&args[1..], true, state, world, host),
        b"-m" => match_zstyle(&args[1..], state, world, host),
        b"-g" => get_zstyle(&args[1..], state, world),
        b"--" | b"-" => define_zstyle(&args[1..], false, state, world),
        other if other.starts_with(b"-") => {
            write_stderr(
                world,
                "zstyle",
                &format!("bad option: {}", String::from_utf8_lossy(other)),
            );
            Ok(ExitStatus::FAILURE)
        }
        _ => define_zstyle(args, false, state, world),
    }
}

fn define_zstyle<W: OsWorld>(
    args: &[SmallBytes],
    eval_mode: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if args.len() < 2 {
        write_stderr(world, "zstyle", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let pattern = args[0].clone();
    let style = args[1].clone();
    let mut values = Vec::with_capacity(args.len().saturating_sub(1));
    if eval_mode {
        values.push(SmallBytes::from_slice(ZSTYLE_EVAL_MARKER));
    }
    values.extend_from_slice(&args[2..]);
    state.zstyles.set(pattern, style, values);
    Ok(ExitStatus::SUCCESS)
}

fn delete_zstyles(args: &[SmallBytes], state: &mut ShellState) {
    match args.len() {
        0 => state.zstyles.clear(),
        1 => {
            let _ = state.zstyles.delete(Some(args[0].as_bytes()), None);
        }
        _ => {
            let pat = args[0].as_bytes();
            for style in &args[1..] {
                let _ = state.zstyles.delete(Some(pat), Some(style.as_bytes()));
            }
        }
    }
}

fn list_zstyles_pretty<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut seen_styles: Vec<&[u8]> = Vec::new();
    for rule in state.zstyles.list() {
        let s = rule.style.as_bytes();
        if !seen_styles.contains(&s) {
            seen_styles.push(s);
        }
    }
    let mut out = Vec::new();
    for style in seen_styles {
        out.extend_from_slice(style);
        out.push(b'\n');
        for rule in state.zstyles.rules_for_style(style) {
            out.extend_from_slice(b"        ");
            let is_eval = is_eval_values(&rule.values);
            if is_eval {
                out.extend_from_slice(b"(eval) ");
            }
            out.extend_from_slice(rule.context_pattern.as_bytes());
            let vals = strip_eval_marker(&rule.values);
            for v in vals {
                out.push(b' ');
                out.extend_from_slice(v.as_bytes());
            }
            out.push(b'\n');
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn list_zstyles_commands<W: OsWorld>(
    args: &[SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let pat_filter = args
        .first()
        .map(|p| compile_pattern_bytes(p.as_bytes(), ZSTYLE_PATTERN_OPTS));
    let style_filter = args.get(1).map(SmallBytes::as_bytes);

    let mut matched_rules: Vec<&osh_state::ZStyleRule> = state
        .zstyles
        .list()
        .iter()
        .filter(|rule| {
            if let Some(ref pat) = pat_filter
                && !pat.is_match(rule.context_pattern.as_bytes())
            {
                return false;
            }
            if let Some(st) = style_filter
                && rule.style.as_bytes() != st
            {
                return false;
            }
            true
        })
        .collect();
    matched_rules.sort_by(|a, b| a.style.cmp(&b.style));

    let mut out = Vec::new();
    for rule in matched_rules {
        out.extend_from_slice(b"zstyle ");
        if is_eval_values(&rule.values) {
            out.extend_from_slice(b"-e ");
        }
        out.extend_from_slice(&quote_zsh_minimal(rule.context_pattern.as_bytes()));
        out.push(b' ');
        out.extend_from_slice(&quote_zsh_minimal(rule.style.as_bytes()));
        for val in strip_eval_marker(&rule.values) {
            out.push(b' ');
            out.extend_from_slice(&quote_zsh_minimal(val.as_bytes()));
        }
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn lookup_zstyle_resolved<W: OsWorld>(
    ctx: &[u8],
    style: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<Option<Vec<SmallBytes>>, VmError> {
    let raw: Option<Vec<SmallBytes>> = state
        .zstyles
        .lookup_with(ctx, style, |pat, text| {
            compile_pattern_bytes(pat, ZSTYLE_PATTERN_OPTS).is_match(text)
        })
        .map(<[SmallBytes]>::to_vec);

    let Some(values) = raw else {
        return Ok(None);
    };
    if !is_eval_values(&values) {
        return Ok(Some(values));
    }

    // Evaluate `-e` rule with a temporary `$reply` array and restore any prior `$reply`.
    let code_parts = strip_eval_marker(&values);
    let mut code = Vec::new();
    for (idx, part) in code_parts.iter().enumerate() {
        if idx > 0 {
            code.push(b' ');
        }
        code.extend_from_slice(part.as_bytes());
    }

    let reply_sym = state.intern_str("reply");
    let saved_reply = state
        .scopes
        .get(reply_sym, state.policy.scope_mode)
        .and_then(|s| s.value.clone());
    let policy = state.policy.clone();
    let _ = state.scopes.set_var(
        reply_sym,
        Value::DenseArray(Vec::new()),
        AssignScope::Default,
        &policy,
    );

    let dialect = state.policy.dialect;
    let status = host.eval_bytes(state, world, dialect, &code)?;
    let evaluated = state
        .scopes
        .get(reply_sym, state.policy.scope_mode)
        .and_then(|s| s.value.as_ref())
        .map(Value::as_slice_elements)
        .unwrap_or_default();

    let restore_policy = state.policy.clone();
    match saved_reply {
        Some(prev) => {
            let _ = state
                .scopes
                .set_var(reply_sym, prev, AssignScope::Default, &restore_policy);
        }
        None => {
            let _ = state.scopes.unset_var(reply_sym, state.policy.scope_mode);
        }
    }

    if status.is_success() {
        Ok(Some(evaluated))
    } else {
        Ok(None)
    }
}

fn lookup_zstyle_scalar<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.len() < 3 {
        write_stderr(world, "zstyle", "not enough arguments for -s");
        return Ok(ExitStatus::FAILURE);
    }
    let param = args[2].as_bytes();
    if !is_valid_ident(param) {
        write_stderr(world, "zstyle", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(vals) =
        lookup_zstyle_resolved(args[0].as_bytes(), args[1].as_bytes(), state, world, host)?
    else {
        let sym = state.intern(param);
        let policy = state.policy.clone();
        state.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::empty()),
            AssignScope::Default,
            &policy,
        )?;
        return Ok(ExitStatus::FAILURE);
    };
    let sep = args.get(3).map_or(b" ".as_slice(), SmallBytes::as_bytes);
    let mut joined = Vec::new();
    for (idx, v) in vals.iter().enumerate() {
        if idx > 0 {
            joined.extend_from_slice(sep);
        }
        joined.extend_from_slice(v.as_bytes());
    }
    let sym = state.intern(param);
    let policy = state.policy.clone();
    state.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(joined)),
        AssignScope::Default,
        &policy,
    )?;
    Ok(ExitStatus::SUCCESS)
}

fn lookup_zstyle_array<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.len() < 3 {
        write_stderr(world, "zstyle", "not enough arguments for -a");
        return Ok(ExitStatus::FAILURE);
    }
    let param = args[2].as_bytes();
    if !is_valid_ident(param) {
        write_stderr(world, "zstyle", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(vals) =
        lookup_zstyle_resolved(args[0].as_bytes(), args[1].as_bytes(), state, world, host)?
    else {
        let sym = state.intern(param);
        let policy = state.policy.clone();
        state.scopes.set_var(
            sym,
            Value::DenseArray(Vec::new()),
            AssignScope::Default,
            &policy,
        )?;
        return Ok(ExitStatus::FAILURE);
    };
    let sym = state.intern(param);
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(sym, Value::DenseArray(vals), AssignScope::Default, &policy)?;
    Ok(ExitStatus::SUCCESS)
}

fn lookup_zstyle_bool<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.len() < 3 {
        write_stderr(world, "zstyle", "not enough arguments for -b");
        return Ok(ExitStatus::FAILURE);
    }
    let param = args[2].as_bytes();
    if !is_valid_ident(param) {
        write_stderr(world, "zstyle", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }
    let vals = lookup_zstyle_resolved(args[0].as_bytes(), args[1].as_bytes(), state, world, host)?;
    let truthy = vals
        .as_deref()
        .is_some_and(|v| v.len() == 1 && is_zstyle_true(v[0].as_bytes()));
    let sym = state.intern(param);
    let policy = state.policy.clone();
    let result = if truthy { "yes" } else { "no" };
    state.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(result)),
        AssignScope::Default,
        &policy,
    )?;
    Ok(if truthy {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    })
}

fn test_zstyle<W: OsWorld>(
    args: &[SmallBytes],
    default_true: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.len() < 2 {
        write_stderr(world, "zstyle", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(vals) =
        lookup_zstyle_resolved(args[0].as_bytes(), args[1].as_bytes(), state, world, host)?
    else {
        return Ok(if default_true {
            ExitStatus::SUCCESS
        } else {
            ExitStatus(2)
        });
    };

    let test_vals = &args[2..];
    let matched = if test_vals.is_empty() {
        vals.len() == 1 && is_zstyle_true(vals[0].as_bytes())
    } else {
        vals.iter()
            .any(|v| test_vals.iter().any(|want| v.as_bytes() == want.as_bytes()))
    };
    Ok(if matched {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    })
}

fn match_zstyle<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.len() < 3 {
        write_stderr(world, "zstyle", "not enough arguments for -m");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(vals) =
        lookup_zstyle_resolved(args[0].as_bytes(), args[1].as_bytes(), state, world, host)?
    else {
        return Ok(ExitStatus::FAILURE);
    };
    let pat = compile_pattern_bytes(args[2].as_bytes(), ZSTYLE_PATTERN_OPTS);
    let matched = vals.iter().any(|v| pat.is_match(v.as_bytes()));
    Ok(if matched {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    })
}

fn get_zstyle<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(param) = args.first() else {
        write_stderr(world, "zstyle", "not enough arguments for -g");
        return Ok(ExitStatus::FAILURE);
    };
    if !is_valid_ident(param.as_bytes()) {
        write_stderr(world, "zstyle", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }
    let result: Vec<SmallBytes> = match args.len() {
        1 => {
            let mut pats: Vec<SmallBytes> = Vec::new();
            for rule in state.zstyles.list() {
                if !pats.contains(&rule.context_pattern) {
                    pats.push(rule.context_pattern.clone());
                }
            }
            pats
        }
        2 => {
            let want_pat = args[1].as_bytes();
            let mut styles: Vec<SmallBytes> = Vec::new();
            for rule in state.zstyles.list() {
                if rule.context_pattern.as_bytes() == want_pat && !styles.contains(&rule.style) {
                    styles.push(rule.style.clone());
                }
            }
            styles
        }
        _ => {
            let want_pat = args[1].as_bytes();
            let want_style = args[2].as_bytes();
            state
                .zstyles
                .list()
                .iter()
                .find(|r| {
                    r.context_pattern.as_bytes() == want_pat && r.style.as_bytes() == want_style
                })
                .map(|r| strip_eval_marker(&r.values).to_vec())
                .unwrap_or_default()
        }
    };
    let sym = state.intern(param.as_bytes());
    let policy = state.policy.clone();
    state.scopes.set_var(
        sym,
        Value::DenseArray(result),
        AssignScope::Default,
        &policy,
    )?;
    Ok(ExitStatus::SUCCESS)
}

fn is_eval_values(values: &[SmallBytes]) -> bool {
    values
        .first()
        .is_some_and(|v| v.as_bytes() == ZSTYLE_EVAL_MARKER)
}

fn strip_eval_marker(values: &[SmallBytes]) -> &[SmallBytes] {
    if is_eval_values(values) {
        &values[1..]
    } else {
        values
    }
}

fn is_zstyle_true(val: &[u8]) -> bool {
    val.eq_ignore_ascii_case(b"yes")
        || val.eq_ignore_ascii_case(b"true")
        || val.eq_ignore_ascii_case(b"on")
        || val == b"1"
}
