//! `zparseopts` builtin from `zsh/zutil`.

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::util::{is_valid_ident, write_stderr};

type OptEntry = (Vec<u8>, Option<SmallBytes>, bool);
type ArrayResults = FxHashMap<SmallBytes, Vec<OptEntry>>;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum ArgMode {
    None,
    Required,
    RequiredSameOrNext,
    Optional,
}

#[derive(Clone, Debug)]
struct OptSpec {
    /// Option token as matched in argv (always has leading `-`, e.g. `"-a"` or `"--long"`).
    opt_token: Vec<u8>,
    /// Spec name without the auto-added leading `-` (for `-M` equivalence lookups).
    spec_name: Vec<u8>,
    arg_mode: ArgMode,
    accumulate: bool,
    target_array: Option<SmallBytes>,
    equiv_target: Option<Vec<u8>>,
}

#[derive(Default)]
struct ZParseFlags {
    delete_matched: bool,
    keep_unknown: bool,
    keep_defaults: bool,
    map_equiv: bool,
    fail_unknown: bool,
    default_assoc: Option<SmallBytes>,
    default_array: Option<SmallBytes>,
}

/// `zparseopts [-D] [-E] [-K] [-M] [-F] [-A assoc] [-a array] [--] specs...`
pub(crate) fn builtin_zparseopts<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut flags = ZParseFlags::default();
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" || b == b"-" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        if !is_zparseopts_flag_cluster(&b[1..]) {
            break;
        }
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'D' => flags.delete_matched = true,
                b'E' => flags.keep_unknown = true,
                b'K' => flags.keep_defaults = true,
                b'M' => flags.map_equiv = true,
                b'F' => flags.fail_unknown = true,
                b'A' => {
                    let name = if ci + 1 < b.len() {
                        SmallBytes::from_slice(&b[ci + 1..])
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.clone()
                    } else {
                        write_stderr(world, "zparseopts", "option requires an argument: -A");
                        return Ok(ExitStatus::FAILURE);
                    };
                    flags.default_assoc = Some(name);
                    break;
                }
                b'a' => {
                    let name = if ci + 1 < b.len() {
                        SmallBytes::from_slice(&b[ci + 1..])
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.clone()
                    } else {
                        write_stderr(world, "zparseopts", "option requires an argument: -a");
                        return Ok(ExitStatus::FAILURE);
                    };
                    flags.default_array = Some(name);
                    break;
                }
                _ => break,
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let raw_specs = &args[idx..];
    let mut specs: Vec<OptSpec> = Vec::with_capacity(raw_specs.len());
    for raw in raw_specs {
        if let Some(spec) = parse_opt_spec(raw.as_bytes()) {
            specs.push(spec);
        }
    }

    if flags.map_equiv {
        resolve_equivalences(&mut specs);
    }

    let params = state.scopes.positional_params().to_vec();
    let mut remaining: Vec<SmallBytes> = Vec::new();
    let mut array_results: ArrayResults = FxHashMap::default();
    let mut assoc_results: FxHashMap<SmallBytes, SmallBytes> = FxHashMap::default();

    let mut pi = 0usize;
    while pi < params.len() {
        let arg = params[pi].as_bytes();
        if arg == b"--" || arg == b"-" {
            if flags.keep_unknown {
                remaining.extend_from_slice(&params[pi..]);
            } else {
                remaining.extend_from_slice(&params[pi + 1..]);
            }
            break;
        }
        if arg.len() < 2 || arg[0] != b'-' {
            if flags.keep_unknown {
                remaining.push(params[pi].clone());
                pi += 1;
                continue;
            }
            remaining.extend_from_slice(&params[pi..]);
            break;
        }

        // 1. Try exact or prefix match on full option token (handles `--long`, `--long=val`, `-foo`).
        if let Some((spec_idx, attached)) = match_full_option(arg, &specs) {
            let spec = &specs[spec_idx];
            let opt_val = match spec.arg_mode {
                ArgMode::None => {
                    if attached.is_some() {
                        if flags.fail_unknown {
                            write_stderr(
                                world,
                                "zparseopts",
                                &format!("unrecognized option: {}", String::from_utf8_lossy(arg)),
                            );
                            return Ok(ExitStatus::FAILURE);
                        }
                        if flags.keep_unknown {
                            remaining.push(params[pi].clone());
                            pi += 1;
                            continue;
                        }
                        remaining.extend_from_slice(&params[pi..]);
                        break;
                    }
                    None
                }
                ArgMode::Optional => attached.map(SmallBytes::from_slice),
                ArgMode::Required | ArgMode::RequiredSameOrNext => {
                    if let Some(val) = attached {
                        Some(SmallBytes::from_slice(val))
                    } else if let Some(next) = params.get(pi + 1) {
                        pi += 1;
                        Some(next.clone())
                    } else {
                        write_stderr(
                            world,
                            "zparseopts",
                            &format!(
                                "missing argument for option: {}",
                                String::from_utf8_lossy(&spec.opt_token)
                            ),
                        );
                        return Ok(ExitStatus::FAILURE);
                    }
                }
            };
            record_match(
                spec,
                opt_val,
                &flags,
                &mut array_results,
                &mut assoc_results,
            );
            pi += 1;
            continue;
        }

        // 2. Try short single-character clustered options (`-ab`, `-abval`).
        if !arg.starts_with(b"--") {
            match try_match_short_cluster(
                arg,
                params.get(pi + 1),
                &specs,
                &flags,
                &mut array_results,
                &mut assoc_results,
                world,
            )? {
                ClusterMatch::Matched(consumed_next) => {
                    pi += if consumed_next { 2 } else { 1 };
                    continue;
                }
                ClusterMatch::FatalError => return Ok(ExitStatus::FAILURE),
                ClusterMatch::NotMatched => {}
            }
        }

        if flags.fail_unknown {
            write_stderr(
                world,
                "zparseopts",
                &format!("bad option: {}", String::from_utf8_lossy(arg)),
            );
            return Ok(ExitStatus::FAILURE);
        }
        if flags.keep_unknown {
            remaining.push(params[pi].clone());
            pi += 1;
            continue;
        }
        remaining.extend_from_slice(&params[pi..]);
        break;
    }

    if flags.delete_matched {
        state.scopes.set_positional_params(remaining);
    }

    commit_results(&flags, &specs, array_results, assoc_results, state, world)?;
    Ok(ExitStatus::SUCCESS)
}

fn is_zparseopts_flag_cluster(chars: &[u8]) -> bool {
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            b'D' | b'E' | b'K' | b'M' | b'F' => i += 1,
            b'A' | b'a' => return true,
            _ => return false,
        }
    }
    true
}

fn parse_opt_spec(raw: &[u8]) -> Option<OptSpec> {
    if raw.is_empty() {
        return None;
    }
    let mut name = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if b == b'\\' && i + 1 < raw.len() {
            name.push(raw[i + 1]);
            i += 2;
            continue;
        }
        // First byte of a spec is always literal (e.g. `+`, `:`, `=`, `\`).
        if i > 0 && matches!(b, b':' | b'+' | b'=') {
            break;
        }
        name.push(b);
        i += 1;
    }
    if name.is_empty() {
        return None;
    }

    let mut rest = &raw[i..];
    let mut accumulate = false;
    let mut arg_mode = ArgMode::None;
    let mut target_array = None;

    if let Some(after) = rest.strip_prefix(b"+") {
        accumulate = true;
        rest = after;
    }
    if let Some(after) = rest.strip_prefix(b"::") {
        arg_mode = ArgMode::Optional;
        rest = after;
    } else if let Some(after) = rest.strip_prefix(b":-") {
        arg_mode = ArgMode::RequiredSameOrNext;
        rest = after;
    } else if let Some(after) = rest.strip_prefix(b":") {
        arg_mode = ArgMode::Required;
        rest = after;
    }
    if let Some(after) = rest.strip_prefix(b"+") {
        accumulate = true;
        rest = after;
    }
    if let Some(after) = rest.strip_prefix(b"=")
        && !after.is_empty()
    {
        target_array = Some(SmallBytes::from_slice(after));
    }

    let mut opt_token = Vec::with_capacity(name.len() + 1);
    opt_token.push(b'-');
    opt_token.extend_from_slice(&name);

    Some(OptSpec {
        opt_token,
        spec_name: name,
        arg_mode,
        accumulate,
        target_array,
        equiv_target: None,
    })
}

fn resolve_equivalences(specs: &mut [OptSpec]) {
    let snapshot: Vec<(Vec<u8>, Option<SmallBytes>)> = specs
        .iter()
        .map(|s| (s.spec_name.clone(), s.target_array.clone()))
        .collect();
    for spec in specs.iter_mut() {
        let Some(ref tgt) = spec.target_array else {
            continue;
        };
        let tgt_b = tgt.as_bytes();
        let matched = snapshot.iter().find(|(name, _)| {
            name.as_slice() == tgt_b || (tgt_b.starts_with(b"-") && name.as_slice() == &tgt_b[1..])
        });
        if let Some((canon_name, canon_array)) = matched {
            spec.equiv_target = Some(canon_name.clone());
            spec.target_array = canon_array.clone();
        }
    }
}

fn match_full_option<'a>(arg: &'a [u8], specs: &[OptSpec]) -> Option<(usize, Option<&'a [u8]>)> {
    // Zsh scans specs in reverse definition order so later specs override earlier ones.
    for (idx, spec) in specs.iter().enumerate().rev() {
        if arg == spec.opt_token.as_slice() {
            return Some((idx, None));
        }
        if spec.arg_mode != ArgMode::None
            && let Some(rest) = arg.strip_prefix(spec.opt_token.as_slice())
            && !rest.is_empty()
        {
            return Some((idx, Some(rest)));
        }
    }
    None
}

enum ClusterMatch {
    Matched(bool),
    NotMatched,
    FatalError,
}

fn try_match_short_cluster<W: OsWorld>(
    arg: &[u8],
    next_param: Option<&SmallBytes>,
    specs: &[OptSpec],
    flags: &ZParseFlags,
    array_results: &mut ArrayResults,
    assoc_results: &mut FxHashMap<SmallBytes, SmallBytes>,
    world: &mut W,
) -> Result<ClusterMatch, VmError> {
    let chars = &arg[1..];
    if chars.len() < 2 {
        return Ok(ClusterMatch::NotMatched);
    }
    let mut steps: Vec<(usize, Option<&[u8]>, bool)> = Vec::new();
    let mut ci = 0usize;
    let mut consumed_next = false;
    while ci < chars.len() {
        let needle = [b'-', chars[ci]];
        let Some(spec_idx) = specs.iter().rposition(|s| s.opt_token.as_slice() == needle) else {
            if flags.fail_unknown {
                write_stderr(
                    world,
                    "zparseopts",
                    &format!("bad option: -{}", chars[ci] as char),
                );
                return Ok(ClusterMatch::FatalError);
            }
            return Ok(ClusterMatch::NotMatched);
        };
        match specs[spec_idx].arg_mode {
            ArgMode::None => {
                steps.push((spec_idx, None, false));
                ci += 1;
            }
            ArgMode::Optional => {
                let tail = &chars[ci + 1..];
                let val = (!tail.is_empty()).then_some(tail);
                steps.push((spec_idx, val, false));
                break;
            }
            ArgMode::Required | ArgMode::RequiredSameOrNext => {
                let tail = &chars[ci + 1..];
                if !tail.is_empty() {
                    steps.push((spec_idx, Some(tail), false));
                } else if next_param.is_some() {
                    steps.push((spec_idx, None, true));
                    consumed_next = true;
                } else {
                    write_stderr(
                        world,
                        "zparseopts",
                        &format!("missing argument for option: -{}", chars[ci] as char),
                    );
                    return Ok(ClusterMatch::FatalError);
                }
                break;
            }
        }
    }

    for (spec_idx, attached, take_next) in steps {
        let val = if let Some(b) = attached {
            Some(SmallBytes::from_slice(b))
        } else if take_next {
            next_param.cloned()
        } else {
            None
        };
        record_match(&specs[spec_idx], val, flags, array_results, assoc_results);
    }
    Ok(ClusterMatch::Matched(consumed_next))
}

fn record_match(
    spec: &OptSpec,
    opt_val: Option<SmallBytes>,
    flags: &ZParseFlags,
    array_results: &mut ArrayResults,
    assoc_results: &mut FxHashMap<SmallBytes, SmallBytes>,
) {
    let key_token = match &spec.equiv_target {
        Some(canon) => {
            let mut k = Vec::with_capacity(canon.len() + 1);
            k.push(b'-');
            k.extend_from_slice(canon);
            k
        }
        None => spec.opt_token.clone(),
    };
    let attach_arg = spec.arg_mode == ArgMode::RequiredSameOrNext;

    if let Some(target_arr) = spec.target_array.as_ref().or(flags.default_array.as_ref()) {
        let entry = array_results.entry(target_arr.clone()).or_default();
        if !spec.accumulate {
            entry.retain(|(tok, _, _)| tok != &key_token);
        }
        entry.push((key_token.clone(), opt_val.clone(), attach_arg));
    }

    if flags.default_assoc.is_some() && spec.target_array.is_none() {
        assoc_results.insert(
            SmallBytes::from(key_token),
            opt_val.unwrap_or_else(SmallBytes::empty),
        );
    }
}

fn commit_results<W: OsWorld>(
    flags: &ZParseFlags,
    specs: &[OptSpec],
    array_results: ArrayResults,
    assoc_results: FxHashMap<SmallBytes, SmallBytes>,
    state: &mut ShellState,
    world: &mut W,
) -> Result<(), VmError> {
    let policy = state.policy.clone();

    if !flags.keep_defaults {
        let mut to_clear: Vec<SmallBytes> = Vec::new();
        if let Some(ref arr) = flags.default_array {
            to_clear.push(arr.clone());
        }
        for spec in specs {
            if let Some(ref arr) = spec.target_array
                && !to_clear.contains(arr)
            {
                to_clear.push(arr.clone());
            }
        }
        for name in to_clear {
            if !array_results.contains_key(&name) && is_valid_ident(name.as_bytes()) {
                let sym = state.intern(name.as_bytes());
                state.scopes.set_var(
                    sym,
                    Value::DenseArray(Vec::new()),
                    AssignScope::Default,
                    &policy,
                )?;
            }
        }
    }

    for (name, items) in array_results {
        if !is_valid_ident(name.as_bytes()) {
            write_stderr(world, "zparseopts", "invalid array parameter name");
            continue;
        }
        let mut flat = Vec::with_capacity(items.len() * 2);
        for (tok, val, attach_arg) in items {
            if attach_arg && let Some(v) = val {
                let mut combined = tok;
                combined.extend_from_slice(v.as_bytes());
                flat.push(SmallBytes::from(combined));
            } else {
                flat.push(SmallBytes::from(tok));
                if let Some(v) = val {
                    flat.push(v);
                }
            }
        }
        let sym = state.intern(name.as_bytes());
        state
            .scopes
            .set_var(sym, Value::DenseArray(flat), AssignScope::Default, &policy)?;
    }

    if let Some(ref assoc_name) = flags.default_assoc {
        if !is_valid_ident(assoc_name.as_bytes()) {
            write_stderr(world, "zparseopts", "invalid associative array name");
        } else if !assoc_results.is_empty() || !flags.keep_defaults {
            let sym = state.intern(assoc_name.as_bytes());
            let mut merged = if flags.keep_defaults {
                match state
                    .scopes
                    .get(sym, state.policy.scope_mode)
                    .and_then(|s| s.value.clone())
                {
                    Some(Value::AssocArray(m)) => *m,
                    _ => FxHashMap::default(),
                }
            } else {
                FxHashMap::default()
            };
            for (k, v) in assoc_results {
                merged.insert(k, v);
            }
            state.scopes.set_var(
                sym,
                Value::AssocArray(Box::new(merged)),
                AssignScope::Default,
                &policy,
            )?;
        }
    }
    Ok(())
}
