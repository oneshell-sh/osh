//! Option collection, attached-prefix matching, and `-s` single-letter stacking for `comparguments`.

use osh_core::SmallBytes;
use osh_state::comp_state::CompArgumentsState;
use rustc_hash::FxHashSet;

use super::spec::{CaDef, OptArgMode};
use super::walk::SetWalk;

/// Result of matching a direct or `=`-attached option argument inside `$PREFIX`.
pub(super) struct AttachedOptMatch {
    pub(super) strip_len: usize,
    pub(super) message: SmallBytes,
    pub(super) action: SmallBytes,
    pub(super) opt_name: SmallBytes,
    pub(super) also_opts: bool,
}

pub(super) fn match_attached_opt_in_prefix(
    def: &CaDef,
    walks: &[&SetWalk],
    prefix: &[u8],
    allow_opt_with_arg: bool,
) -> Option<AttachedOptMatch> {
    // 2a. `--opt=val` or `-a=val` (exact `=` present in `prefix`).
    if let Some(eq) = prefix.iter().position(|&b| b == b'=') {
        let head = &prefix[..eq];
        for w in walks {
            if w.opts_ended {
                continue;
            }
            if let Some((si, oi)) = w.lookup_exact_opt(def, head) {
                let opt = &def.sets[si].opts[oi];
                if !opt.args.is_empty()
                    && matches!(opt.arg_mode, OptArgMode::OptEqual | OptArgMode::MandEqual)
                {
                    return Some(AttachedOptMatch {
                        strip_len: eq + 1,
                        message: opt.args[0].message.clone(),
                        action: opt.args[0].action.clone(),
                        opt_name: opt.name.clone(),
                        also_opts: false,
                    });
                }
            }
        }
    }

    // 2b. Direct option arg (`-a+`, `-a-`, or `-a=` with `-s`) when `prefix` starts with `opt.name`
    //     and `prefix` is NOT a strict prefix of another longer non-excluded option.
    let has_longer_opt = walks.iter().any(|w| {
        !w.opts_ended
            && w.visible_sets().any(|si| {
                def.sets[si].opts.iter().any(|o| {
                    !o.hidden
                        && !w.is_opt_excluded(def, si, o)
                        && o.name.len() > prefix.len()
                        && o.name.as_bytes().starts_with(prefix)
                })
            })
    });
    if has_longer_opt {
        return None;
    }

    for w in walks {
        if w.opts_ended {
            continue;
        }
        for si in w.visible_sets() {
            for opt in &def.sets[si].opts {
                if opt.args.is_empty() || w.is_opt_excluded(def, si, opt) {
                    continue;
                }
                let direct_ok = matches!(
                    opt.arg_mode,
                    OptArgMode::DirectOrNext | OptArgMode::DirectOnly
                ) || (def.single_letter && opt.arg_mode == OptArgMode::OptEqual);
                if direct_ok && prefix.starts_with(opt.name.as_bytes()) {
                    // For `-a=` with `-s`: `tst -a=` hits 2a above; `tst -a` hits here!
                    if opt.arg_mode == OptArgMode::OptEqual
                        && prefix.get(opt.name.len()) == Some(&b'=')
                    {
                        continue;
                    }
                    let also_opts = allow_opt_with_arg && prefix.len() == opt.name.len();
                    return Some(AttachedOptMatch {
                        strip_len: opt.name.len(),
                        message: opt.args[0].message.clone(),
                        action: opt.args[0].action.clone(),
                        opt_name: opt.name.clone(),
                        also_opts,
                    });
                }
            }
        }
    }

    // 2c. Stacked single-letter prefix ending in a direct-arg option (`-s`, e.g. `-ba1` where `-a+`).
    if def.single_letter
        && prefix.len() >= 3
        && matches!(prefix[0], b'-' | b'+')
        && prefix[1] != prefix[0]
    {
        let sign = prefix[0];
        for w in walks {
            if w.opts_ended {
                continue;
            }
            let mut pos = 1usize;
            while pos < prefix.len() {
                let probe = [sign, prefix[pos]];
                let Some((si, oi)) = w.lookup_exact_opt(def, &probe) else {
                    break;
                };
                let opt = &def.sets[si].opts[oi];
                let direct_ok = !opt.args.is_empty()
                    && matches!(
                        opt.arg_mode,
                        OptArgMode::DirectOrNext | OptArgMode::DirectOnly | OptArgMode::OptEqual
                    );
                if direct_ok {
                    let strip_len = if opt.arg_mode == OptArgMode::OptEqual
                        && prefix.get(pos + 1) == Some(&b'=')
                    {
                        pos + 2
                    } else {
                        pos + 1
                    };
                    return Some(AttachedOptMatch {
                        strip_len,
                        message: opt.args[0].message.clone(),
                        action: opt.args[0].action.clone(),
                        opt_name: opt.name.clone(),
                        also_opts: false,
                    });
                }
                pos += 1;
            }
        }
    }

    None
}

pub(super) fn collect_options(
    def: &CaDef,
    walks: &[&SetWalk],
    prefix: &[u8],
    out: &mut CompArgumentsState,
) {
    // Handle `-s` single-letter stacking on `prefix` (e.g. `-ad`, `-ab`, `+c`, `-c`).
    let mut stack_walks: Vec<SetWalk> = Vec::new();
    let mut non_stack_walks: Vec<&SetWalk> = Vec::new();
    let mut stacking_active = false;
    let mut exact_single_end: Option<OptArgMode> = None;

    if def.single_letter
        && prefix.len() >= 2
        && matches!(prefix[0], b'-' | b'+')
        && prefix[1] != prefix[0]
    {
        let sign = prefix[0];
        // Check if `prefix` is an exact multi-char option (like `-ad` on Y03 line 626) — if so,
        // do NOT treat it as stacked single-letter options!
        let is_exact_multi = prefix.len() >= 3
            && walks.iter().any(|w| {
                w.lookup_exact_opt(def, prefix)
                    .is_some_and(|(si, oi)| !w.is_opt_excluded(def, si, &def.sets[si].opts[oi]))
            });
        if !is_exact_multi {
            for &w in walks {
                let mut cw = w.clone();
                let mut ok = true;
                let mut last_mode = OptArgMode::Next;
                for &ch in &prefix[1..] {
                    let probe = [sign, ch];
                    let Some((si, oi)) = cw.lookup_exact_opt(def, &probe) else {
                        ok = false;
                        break;
                    };
                    let opt = &def.sets[si].opts[oi];
                    if cw.is_opt_excluded(def, si, opt) {
                        ok = false;
                        break;
                    }
                    last_mode = if opt.args.is_empty() {
                        OptArgMode::Next
                    } else {
                        opt.arg_mode
                    };
                    cw.used_opts.insert(opt.name.clone());
                    cw.apply_exclusions(
                        def,
                        si,
                        opt.group_idx,
                        &opt.exclusions,
                        opt.explicit_empty_excl,
                        Some(prefix),
                    );
                }
                if ok {
                    stack_walks.push(cw);
                    stacking_active = true;
                    exact_single_end = Some(last_mode);
                } else {
                    non_stack_walks.push(w);
                }
            }
        }
    }

    let effective_walks: Vec<&SetWalk> = if stacking_active {
        stack_walks.iter().chain(non_stack_walks).collect()
    } else {
        walks.to_vec()
    };

    let mut seen_names: FxHashSet<SmallBytes> = FxHashSet::default();
    let mut exact_only_match = false;

    for w in &effective_walks {
        for si in w.visible_sets() {
            for opt in &def.sets[si].opts {
                if opt.hidden {
                    continue;
                }
                if w.is_opt_excluded(def, si, opt) {
                    continue;
                }
                if !seen_names.insert(opt.name.clone()) {
                    continue;
                }
                let entry = format_opt_entry(opt.name.as_bytes(), opt.desc.as_bytes());
                match opt.arg_mode {
                    OptArgMode::Next => out.opt_next.push(entry),
                    OptArgMode::DirectOnly => out.opt_direct.push(entry),
                    OptArgMode::DirectOrNext => out.opt_odirect.push(entry),
                    OptArgMode::OptEqual | OptArgMode::MandEqual => out.opt_equal.push(entry),
                }
            }
        }
    }

    // Check if `prefix` is already an exact non-repeatable option (e.g. `tst -x\t` on Y03 lines 202, 213)
    // and no options remain in `opt_next/direct/odirect/equal`.
    if !prefix.is_empty()
        && out.opt_next.is_empty()
        && out.opt_direct.is_empty()
        && out.opt_odirect.is_empty()
        && out.opt_equal.is_empty()
    {
        exact_only_match = walks.iter().any(|w| {
            w.lookup_exact_opt(def, prefix).is_some_and(|(si, oi)| {
                let opt = &def.sets[si].opts[oi];
                !opt.hidden && !w.is_opt_excluded(def, si, opt)
            })
        });
    }

    if stacking_active {
        let has_more_single = out
            .opt_next
            .iter()
            .chain(&out.opt_direct)
            .chain(&out.opt_odirect)
            .chain(&out.opt_equal)
            .any(|e| {
                let name = e.as_bytes().split(|&b| b == b':').next().unwrap_or(b"");
                name.len() == 2 && name[0] == prefix[0]
            });
        let has_longer_multi = out
            .opt_next
            .iter()
            .chain(&out.opt_direct)
            .chain(&out.opt_odirect)
            .chain(&out.opt_equal)
            .any(|e| {
                let name = e.as_bytes().split(|&b| b == b':').next().unwrap_or(b"");
                name.len() > prefix.len() && name.starts_with(prefix)
            });

        if !has_more_single && !has_longer_multi {
            out.single_mode = Some(SmallBytes::from(match exact_single_end {
                Some(OptArgMode::DirectOnly | OptArgMode::DirectOrNext) => "direct",
                Some(OptArgMode::OptEqual | OptArgMode::MandEqual) => "equal",
                _ => "next",
            }));
        } else {
            out.single_mode = Some(SmallBytes::from("yes"));
        }
    }

    let any_opts = !out.opt_next.is_empty()
        || !out.opt_direct.is_empty()
        || !out.opt_odirect.is_empty()
        || !out.opt_equal.is_empty();
    out.allow_opts = any_opts || stacking_active;
    out.exact_opt_only = exact_only_match;
}

pub(super) fn format_opt_entry(name: &[u8], desc: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(name.len() + desc.len() + 4);
    for &b in name {
        if b == b':' || b == b'\\' {
            out.push(b'\\');
        }
        out.push(b);
    }
    if !desc.is_empty() {
        out.push(b':');
        for &b in desc {
            if b == b'\\' {
                out.push(b'\\');
            }
            out.push(b);
        }
    }
    SmallBytes::from(out)
}

pub(super) fn push_unique_arg(
    out: &mut CompArgumentsState,
    msg: &SmallBytes,
    act: &SmallBytes,
    subc: String,
) {
    let subc_b = SmallBytes::from(subc);
    for i in 0..out.descrs.len() {
        if out.descrs[i] == *msg && out.actions[i] == *act && out.subcs[i] == subc_b {
            return;
        }
    }
    out.descrs.push(msg.clone());
    out.actions.push(act.clone());
    out.subcs.push(subc_b);
}
