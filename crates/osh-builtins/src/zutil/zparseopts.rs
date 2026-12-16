//! `zparseopts` builtin from `zsh/zutil`.

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::util::{is_valid_ident, write_stderr};

type OptEntry = (Vec<u8>, Option<SmallBytes>);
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
        if b == b"--" {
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
        if arg == b"--" {
            remaining.extend_from_slice(&params[pi..]);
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
        if !arg.starts_with(b"--")
            && let Some(consumed_next) = try_match_short_cluster(
                arg,
                params.get(pi + 1),
                &specs,
                &flags,
                &mut array_results,
                &mut assoc_results,
                world,
            )?
        {
            pi += if consumed_next { 2 } else { 1 };
            continue;
        }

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
    let (head, target_array) = match raw.iter().position(|&b| b == b'=') {
        Some(eq) => (
            &raw[..eq],
            (!raw[eq + 1..].is_empty()).then(|| SmallBytes::from_slice(&raw[eq + 1..])),
        ),
        None => (raw, None),
    };
    if head.is_empty() {
        return None;
    }

    let mut slice = head;
    let mut accumulate = false;
    if let Some(stripped) = slice.strip_suffix(b"+") {
        accumulate = true;
        slice = stripped;
    }
    let arg_mode = if let Some(stripped) = slice.strip_suffix(b"::") {
        slice = stripped;
        ArgMode::Optional
    } else if let Some(stripped) = slice.strip_suffix(b":-") {
        slice = stripped;
        ArgMode::RequiredSameOrNext
    } else if let Some(stripped) = slice.strip_suffix(b":") {
        slice = stripped;
        ArgMode::Required
    } else {
        ArgMode::None
    };
    if let Some(stripped) = slice.strip_suffix(b"+") {
        accumulate = true;
        slice = stripped;
    }
    if slice.is_empty() {
        return None;
    }

    let mut opt_token = Vec::with_capacity(slice.len() + 1);
    opt_token.push(b'-');
    opt_token.extend_from_slice(slice);

    Some(OptSpec {
        opt_token,
        spec_name: slice.to_vec(),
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
    // Prefer exact token match first.
    for (idx, spec) in specs.iter().enumerate() {
        if arg == spec.opt_token.as_slice() {
            return Some((idx, None));
        }
    }
    // Check `--long=value` or attached argument for options that accept an argument.
    let mut best: Option<(usize, usize, &'a [u8])> = None;
    for (idx, spec) in specs.iter().enumerate() {
        if spec.arg_mode == ArgMode::None {
            continue;
        }
        if let Some(rest) = arg.strip_prefix(spec.opt_token.as_slice()) {
            let val = if spec.opt_token.starts_with(b"--") {
                rest.strip_prefix(b"=")
            } else if !rest.is_empty() {
                Some(rest)
            } else {
                None
            };
            if let Some(v) = val
                && best.is_none_or(|(_, best_len, _)| spec.opt_token.len() > best_len)
            {
                best = Some((idx, spec.opt_token.len(), v));
            }
        }
    }
    best.map(|(idx, _, val)| (idx, Some(val)))
}

fn try_match_short_cluster<W: OsWorld>(
    arg: &[u8],
    next_param: Option<&SmallBytes>,
    specs: &[OptSpec],
    flags: &ZParseFlags,
    array_results: &mut ArrayResults,
    assoc_results: &mut FxHashMap<SmallBytes, SmallBytes>,
    world: &mut W,
) -> Result<Option<bool>, VmError> {
    let chars = &arg[1..];
    if chars.len() < 2 {
        return Ok(None);
    }
    // Pre-validate that every character in the cluster matches a single-char spec.
    let mut steps: Vec<(usize, Option<&[u8]>, bool)> = Vec::new();
    let mut ci = 0usize;
    let mut consumed_next = false;
    while ci < chars.len() {
        let needle = [b'-', chars[ci]];
        let Some(spec_idx) = specs.iter().position(|s| s.opt_token.as_slice() == needle) else {
            return Ok(None);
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
                    return Ok(None);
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
    Ok(Some(consumed_next))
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

    if let Some(target_arr) = spec.target_array.as_ref().or(flags.default_array.as_ref()) {
        let entry = array_results.entry(target_arr.clone()).or_default();
        if !spec.accumulate {
            entry.retain(|(tok, _)| tok != &key_token);
        }
        entry.push((key_token.clone(), opt_val.clone()));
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
        for (tok, val) in items {
            flat.push(SmallBytes::from(tok));
            if let Some(v) = val {
                flat.push(v);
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
                    Some(Value::AssocArray(m)) => m,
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
                Value::AssocArray(merged),
                AssignScope::Default,
                &policy,
            )?;
        }
    }
    Ok(())
}
