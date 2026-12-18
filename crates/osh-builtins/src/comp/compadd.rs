//! `compadd` builtin (`zsh/complete`): registers completion candidates, descriptions (`-X`),
//! messages (`-x`), display strings (`-d`), ignored patterns (`-F`), array queries (`-O`/`-A`/`-D`),
//! sorting (`-o[spec]`), and deduplication (`-J`/`-V`/`-1`/`-2`).

use std::cmp::Ordering;
use std::path::Path;

use osh_core::{ExitStatus, SmallBytes};
use osh_pattern::{Pattern, PatternOpts, compile_pattern_bytes};
use osh_state::comp_state::{CompDedupMode, CompGroup, CompMatch, CompSortOrder};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use super::{
    read_comp_array, read_comp_scalar, set_comp_array, set_compstate_entry, sync_compstate_metrics,
};

/// Parsed `compadd` flag set.
#[derive(Default)]
struct CompAddOpts {
    prefix: SmallBytes,
    suffix: SmallBytes,
    explicit_suffix: bool,
    hpre: SmallBytes,
    hsuf: SmallBytes,
    ipre: Option<SmallBytes>,
    isuf: Option<SmallBytes>,
    group: SmallBytes,
    group_unsorted: bool,
    explanation: Option<SmallBytes>,
    message: Option<SmallBytes>,
    disp_array: Option<SmallBytes>,
    ignored_array: Option<SmallBytes>,
    file_prefix: SmallBytes,
    match_spec: Option<SmallBytes>,
    out_matches_var: Option<SmallBytes>,
    out_array_var: Option<SmallBytes>,
    delete_array_var: Option<SmallBytes>,
    list_one_per_line: bool,
    no_quote: bool,
    is_file: bool,
    auto_remove_suffix: bool,
    hidden: bool,
    unmatched: bool,
    array_names: bool,
    assoc_keys: bool,
    dedup_1: bool,
    dedup_2: bool,
    sort_specs: Vec<SmallBytes>,
    empty_count: usize,
}

/// `compadd [options] [--] [words...]`
pub(crate) fn builtin_compadd<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !state.comp.as_deref().is_some_and(|c| c.session.active) {
        return Ok(ExitStatus::FAILURE);
    }

    let (opts, raw_words) = parse_compadd_args(args);

    // Gather candidate strings (expanding `-a` array names or `-k` assoc keys if requested,
    // including virtual `zsh/parameter` arrays like `commands`, `parameters`, `functions`).
    let mut candidates: Vec<SmallBytes> = Vec::new();
    if opts.array_names || opts.assoc_keys {
        for name in raw_words {
            if let Some(elems) =
                read_candidates_from_var(name.as_bytes(), opts.assoc_keys, state, world, host)
            {
                candidates.extend(elems);
            }
        }
    } else {
        candidates.extend_from_slice(raw_words);
    }

    let disp_items = opts
        .disp_array
        .as_ref()
        .map(|arr| read_comp_array(state, arr.as_bytes()));

    // Compile `-F` ignored-patterns (array name or inline pattern like `'(foo bar)'`).
    let ignored_pats = load_ignored_patterns(opts.ignored_array.as_ref(), state);

    let cur_prefix = read_comp_scalar(state, b"PREFIX");
    let cur_suffix = read_comp_scalar(state, b"SUFFIX");
    let cur_iprefix = opts
        .ipre
        .clone()
        .unwrap_or_else(|| read_comp_scalar(state, b"IPREFIX"));
    let cur_isuffix = opts
        .isuf
        .clone()
        .unwrap_or_else(|| read_comp_scalar(state, b"ISUFFIX"));

    // Determine effective prefix/suffix to match against candidate strings.
    let match_pre = strip_hidden_prefix(cur_prefix.as_bytes(), opts.hpre.as_bytes());
    let match_suf = strip_hidden_suffix(cur_suffix.as_bytes(), opts.hsuf.as_bytes());

    let mut matched_indices: Vec<usize> = Vec::new();
    let mut matched_strings: Vec<SmallBytes> = Vec::new();

    for (idx, cand) in candidates.iter().enumerate() {
        let mut full = Vec::with_capacity(opts.prefix.len() + cand.len() + opts.suffix.len());
        full.extend_from_slice(opts.prefix.as_bytes());
        full.extend_from_slice(cand.as_bytes());
        if !opts.unmatched && !candidate_matches(&full, match_pre, match_suf) {
            continue;
        }
        if !ignored_pats.is_empty() && ignored_pats.iter().any(|p| p.is_match(cand.as_bytes())) {
            continue;
        }
        matched_indices.push(idx);
        matched_strings.push(cand.clone());
    }

    // Handle query-only flags (`-O`, `-A`, `-D`) without adding matches to the session.
    if opts.out_matches_var.is_some()
        || opts.out_array_var.is_some()
        || opts.delete_array_var.is_some()
    {
        if let Some(ref var) = opts.out_matches_var {
            set_comp_array(state, var.as_bytes(), matched_strings.clone());
        }
        if let Some(ref var) = opts.out_array_var {
            set_comp_array(state, var.as_bytes(), matched_strings.clone());
        }
        if let Some(ref var) = opts.delete_array_var {
            let arr = read_comp_array(state, var.as_bytes());
            let mut kept = Vec::new();
            for (i, item) in arr.into_iter().enumerate() {
                if matched_indices.contains(&i) {
                    kept.push(item);
                }
            }
            set_comp_array(state, var.as_bytes(), kept);
        }
        return Ok(if matched_strings.is_empty() {
            ExitStatus::FAILURE
        } else {
            ExitStatus::SUCCESS
        });
    }

    // Parse merged `-o[spec]` sorting flags (e.g. `_wanted` adds `-o reverse,numeric` + caller `-o match`).
    let (sort_order_override, sort_by_match, explicit_sort) = parse_sort_specs(&opts.sort_specs);

    // Register into the target group.
    let group_name = if opts.group.is_empty() {
        SmallBytes::from("-default-")
    } else {
        opts.group.clone()
    };
    let sorted = !opts.group_unsorted;

    let added_any = {
        let sess = &mut state.comp_mut().session;
        let grp = sess.group_mut(group_name.as_bytes(), sorted);
        if let Some(order) = sort_order_override {
            grp.sort_order = order;
        }
        if opts.dedup_2 {
            grp.dedup_mode = CompDedupMode::None;
        } else if opts.dedup_1 {
            grp.dedup_mode = CompDedupMode::Consecutive;
        }
        if let Some(ref exp) = opts.explanation
            && !exp.is_empty()
            && !grp.explanations.contains(exp)
        {
            grp.explanations.push(exp.clone());
        }
        if let Some(ref msg) = opts.message
            && !msg.is_empty()
            && !grp.messages.contains(msg)
        {
            grp.messages.push(msg.clone());
        }

        let cwd_str = if opts.is_file && opts.suffix.is_empty() {
            world.getcwd().map_or_else(
                |_| "/".to_owned(),
                |c| String::from_utf8_lossy(c.as_bytes()).into_owned(),
            )
        } else {
            String::new()
        };
        let before = grp.matches.len();
        for (pos, &orig_idx) in matched_indices.iter().enumerate() {
            let text = matched_strings[pos].clone();
            let disp = disp_items.as_ref().and_then(|d| d.get(orig_idx)).cloned();
            let mut eff_suf = opts.suffix.clone();
            let mut eff_auto_rem = opts.auto_remove_suffix;
            if opts.is_file
                && eff_suf.is_empty()
                && !text.as_bytes().ends_with(b"/")
                && is_match_dir(
                    &cwd_str,
                    opts.file_prefix.as_bytes(),
                    text.as_bytes(),
                    opts.no_quote,
                    world,
                )
            {
                eff_suf = SmallBytes::from("/");
                eff_auto_rem = true;
            }
            grp.matches.push(CompMatch {
                text,
                ipre: cur_iprefix.clone(),
                pre: opts.prefix.clone(),
                hpre: opts.hpre.clone(),
                hsuf: opts.hsuf.clone(),
                suf: eff_suf,
                explicit_suffix: opts.explicit_suffix,
                isuf: cur_isuffix.clone(),
                disp,
                no_quote: opts.no_quote,
                is_file: opts.is_file,
                file_prefix: opts.file_prefix.clone(),
                auto_remove_suffix: eff_auto_rem,
                hidden: opts.hidden,
                list_one_per_line: opts.list_one_per_line,
                sort_by_match,
                explicit_sort,
                insert_positions: Vec::new(),
            });
        }
        // Handle `-E <n>` empty/display-only entries.
        for e_idx in 0..opts.empty_count {
            let disp = disp_items.as_ref().and_then(|d| d.get(e_idx)).cloned();
            grp.matches.push(CompMatch {
                text: SmallBytes::empty(),
                ipre: cur_iprefix.clone(),
                pre: SmallBytes::empty(),
                hpre: SmallBytes::empty(),
                hsuf: SmallBytes::empty(),
                suf: SmallBytes::empty(),
                explicit_suffix: true,
                isuf: cur_isuffix.clone(),
                disp,
                no_quote: true,
                is_file: false,
                file_prefix: SmallBytes::empty(),
                auto_remove_suffix: false,
                hidden: opts.hidden,
                list_one_per_line: opts.list_one_per_line,
                sort_by_match,
                explicit_sort,
                insert_positions: Vec::new(),
            });
        }
        grp.matches.len() > before || opts.message.is_some()
    };

    sync_compstate_metrics(state);
    if !added_any && opts.message.is_none() {
        return Ok(ExitStatus::FAILURE);
    }
    if opts.unmatched && !matched_strings.is_empty() {
        set_compstate_entry(state, b"exact", SmallBytes::empty());
    }
    Ok(ExitStatus::SUCCESS)
}

/// Finalizes group ordering, sorting, and deduplication on all groups in `groups`.
pub(crate) fn finalize_comp_groups(groups: &mut [CompGroup], group_order: &[SmallBytes]) {
    for g in groups.iter_mut() {
        finalize_single_group(g);
    }
    if !group_order.is_empty() {
        groups.sort_by_key(|g| {
            group_order
                .iter()
                .position(|name| name == &g.name)
                .unwrap_or(usize::MAX)
        });
    }
}

fn finalize_single_group(g: &mut CompGroup) {
    if g.matches.is_empty() {
        return;
    }

    // 1. Sort if group is sorted (or `-o` explicitly requested a sort order).
    match g.sort_order {
        CompSortOrder::Unsorted => {}
        CompSortOrder::Lex => {
            g.matches
                .sort_by(|a, b| cmp_zsh_lex(a.sort_key().as_bytes(), b.sort_key().as_bytes()));
        }
        CompSortOrder::LexRev => {
            g.matches
                .sort_by(|a, b| cmp_zsh_lex(b.sort_key().as_bytes(), a.sort_key().as_bytes()));
        }
        CompSortOrder::Numeric => {
            g.matches
                .sort_by(|a, b| cmp_zsh_numeric(a.sort_key().as_bytes(), b.sort_key().as_bytes()));
        }
        CompSortOrder::NumericRev => {
            g.matches
                .sort_by(|a, b| cmp_zsh_numeric(b.sort_key().as_bytes(), a.sort_key().as_bytes()));
        }
    }

    // 2. Deduplicate:
    //    - Sorted groups (`-J`): deduplicate equal `(text, pre, suf, disp)` matches.
    //    - Unsorted groups (`-V`): matches with identical display string and NO `-d`
    //      display array hide duplicate visible strings (Y01 tests 6, 7, 8!).
    if g.sorted {
        match g.dedup_mode {
            CompDedupMode::None => {}
            CompDedupMode::Consecutive => {
                g.matches.dedup_by(|a, b| {
                    a.text == b.text && a.pre == b.pre && a.suf == b.suf && a.disp == b.disp
                });
            }
            CompDedupMode::All => {
                let mut seen: Vec<(SmallBytes, SmallBytes, SmallBytes, Option<SmallBytes>)> =
                    Vec::with_capacity(g.matches.len());
                g.matches.retain(|m| {
                    let key = (m.text.clone(), m.pre.clone(), m.suf.clone(), m.disp.clone());
                    if seen.contains(&key) {
                        false
                    } else {
                        seen.push(key);
                        true
                    }
                });
            }
        }
    } else if g.dedup_mode != CompDedupMode::None || g.matches.iter().any(|m| m.disp.is_none()) {
        // Zsh `-V` nosort dedup rule (Y01 tests 6, 7, 8):
        // - If matches have explicit `-d` display strings (`m.disp.is_some()`), keep same-string
        //   non-duplicate matches visible (different `-S` suffix -> distinct match).
        // - If matches do NOT have `-d` display strings (`m.disp.is_none()`), mark later matches
        //   with the same display text (`pre + text`) as `hidden = true` so the list only displays
        //   `foo` once while keeping all matches available for menu selection!
        let mut seen_plain: Vec<SmallBytes> = Vec::new();
        for m in &mut g.matches {
            if m.disp.is_none() {
                let disp_key = m.display_text();
                if seen_plain.contains(&disp_key) {
                    m.hidden = true;
                } else {
                    seen_plain.push(disp_key);
                }
            }
        }
    }
}

/// Zsh `compadd` lexicographical comparison ignoring unescaped backslashes (Y01 test 20:
/// `sortnobslash` orders `\!foo`, `\#foo`, `Afoo`, `\\foo`, `bfoo`, `\|foo`, `\~foo`).
fn cmp_zsh_lex(a: &[u8], b: &[u8]) -> Ordering {
    let strip_bs = |s: &[u8]| -> Vec<u8> {
        let mut out = Vec::with_capacity(s.len());
        let mut i = 0;
        while i < s.len() {
            if s[i] == b'\\' && i + 1 < s.len() {
                out.push(s[i + 1]);
                i += 2;
            } else {
                out.push(s[i]);
                i += 1;
            }
        }
        out
    };
    strip_bs(a).cmp(&strip_bs(b)).then_with(|| a.cmp(b))
}

/// Zsh natural numeric comparison (`r1.2 < r1.10`, `r1.10 < r2.3`).
fn cmp_zsh_numeric(a: &[u8], b: &[u8]) -> Ordering {
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < a.len() && ib < b.len() {
        if a[ia].is_ascii_digit() && b[ib].is_ascii_digit() {
            let sa = ia;
            while ia < a.len() && a[ia].is_ascii_digit() {
                ia += 1;
            }
            let sb = ib;
            while ib < b.len() && b[ib].is_ascii_digit() {
                ib += 1;
            }
            let na = &a[sa..ia];
            let nb = &b[sb..ib];
            let ta = na
                .iter()
                .position(|&c| c != b'0')
                .map_or(&na[na.len() - 1..], |p| &na[p..]);
            let tb = nb
                .iter()
                .position(|&c| c != b'0')
                .map_or(&nb[nb.len() - 1..], |p| &nb[p..]);
            let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ord = a[ia].cmp(&b[ib]);
            if ord != Ordering::Equal {
                return ord;
            }
            ia += 1;
            ib += 1;
        }
    }
    a.len().cmp(&b.len())
}

fn parse_sort_specs(specs: &[SmallBytes]) -> (Option<CompSortOrder>, bool, bool) {
    if specs.is_empty() {
        return (None, false, false);
    }
    let mut numeric = false;
    let mut reverse = false;
    let mut nosort = false;
    let mut by_match = false;
    let mut saw_order = false;
    for raw in specs {
        let s = String::from_utf8_lossy(raw.as_bytes());
        if s.is_empty() {
            // Bare `-o` means sort by match string even when `-d` display array is provided.
            by_match = true;
            saw_order = true;
            continue;
        }
        for tok in s.split(',') {
            match tok.trim() {
                "num" | "numeric" => {
                    numeric = true;
                    saw_order = true;
                }
                "rev" | "reverse" => {
                    reverse = true;
                    saw_order = true;
                }
                "nosort" | "false" | "no" | "off" => {
                    nosort = true;
                    saw_order = true;
                }
                "match" => by_match = true,
                "all" | "order" | "size" => saw_order = true,
                _ => {}
            }
        }
    }
    let order = if nosort {
        Some(CompSortOrder::Unsorted)
    } else if numeric && reverse {
        Some(CompSortOrder::NumericRev)
    } else if numeric {
        Some(CompSortOrder::Numeric)
    } else if reverse {
        Some(CompSortOrder::LexRev)
    } else if saw_order {
        Some(CompSortOrder::Lex)
    } else {
        None
    };
    (order, by_match, true)
}

fn read_candidates_from_var<W: OsWorld>(
    name: &[u8],
    assoc_keys: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Option<Vec<SmallBytes>> {
    if let Some(sym) = state.interner.lookup(name)
        && let Some(val) = state
            .scopes
            .get(sym, state.policy.scope_mode)
            .and_then(|s| s.value.as_ref())
    {
        if assoc_keys {
            if let Value::AssocArray(map) = val {
                return Some(map.keys().cloned().collect());
            }
        } else {
            return Some(val.as_slice_elements());
        }
    }
    // Fallback for dynamic `zsh/parameter` virtual arrays (`commands`, `parameters`, `functions`, ...).
    if name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') && !name.is_empty() {
        let mut script = Vec::with_capacity(name.len() + 32);
        script.extend_from_slice(b"__osh_comp_tmp=( ");
        if assoc_keys {
            script.extend_from_slice(b"\"${(@k)");
        } else {
            script.extend_from_slice(b"\"${(@)");
        }
        script.extend_from_slice(name);
        script.extend_from_slice(b"}\" )");
        let dialect = state.policy.dialect;
        if host.eval_bytes(state, world, dialect, &script).is_ok() {
            let elems = read_comp_array(state, b"__osh_comp_tmp");
            let sym = state.intern(b"__osh_comp_tmp");
            let _ = state.scopes.unset_var(sym, state.policy.scope_mode);
            return Some(elems);
        }
    }
    None
}

fn is_match_dir<W: OsWorld>(
    cwd: &str,
    file_prefix: &[u8],
    text: &[u8],
    unescape_bs: bool,
    world: &W,
) -> bool {
    let raw_name = if unescape_bs {
        unescape_backslashes(text)
    } else {
        text.to_vec()
    };
    let pre_str = String::from_utf8_lossy(file_prefix);
    let name_str = String::from_utf8_lossy(&raw_name);
    let rel = if pre_str.is_empty() {
        name_str.into_owned()
    } else if pre_str.ends_with('/') {
        format!("{pre_str}{name_str}")
    } else {
        format!("{pre_str}/{name_str}")
    };
    let full = if Path::new(&rel).is_absolute() {
        rel
    } else {
        format!("{cwd}/{rel}")
    };
    osh_core::NulFreeBytes::new(full.as_bytes())
        .ok()
        .and_then(|p| world.stat(&p).ok())
        .is_some_and(|st| st.is_dir)
}

pub(crate) fn unescape_backslashes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            out.push(bytes[i + 1]);
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn load_ignored_patterns(spec: Option<&SmallBytes>, state: &ShellState) -> Vec<Pattern> {
    let Some(raw) = spec else {
        return Vec::new();
    };
    let b = raw.as_bytes();
    let pat_list: Vec<SmallBytes> = if b.starts_with(b"(") && b.ends_with(b")") {
        let inner = String::from_utf8_lossy(&b[1..b.len() - 1]);
        inner.split_whitespace().map(SmallBytes::from).collect()
    } else {
        read_comp_array(state, b)
    };
    let opts = PatternOpts {
        extended_glob: true,
        ..PatternOpts::default()
    };
    pat_list
        .iter()
        .map(|p| compile_pattern_bytes(p.as_bytes(), opts))
        .collect()
}

fn strip_hidden_prefix<'a>(prefix: &'a [u8], hpre: &[u8]) -> &'a [u8] {
    if !hpre.is_empty()
        && let Some(rest) = prefix.strip_prefix(hpre)
    {
        return rest;
    }
    prefix
}

fn strip_hidden_suffix<'a>(suffix: &'a [u8], hsuf: &[u8]) -> &'a [u8] {
    if !hsuf.is_empty()
        && let Some(rest) = suffix.strip_suffix(hsuf)
    {
        return rest;
    }
    suffix
}

fn candidate_matches(cand: &[u8], prefix: &[u8], suffix: &[u8]) -> bool {
    if !cand.starts_with(prefix) {
        return false;
    }
    if !suffix.is_empty() && !cand[prefix.len()..].ends_with(suffix) {
        return false;
    }
    true
}

fn parse_compadd_args<'a>(args: &'a [SmallBytes]) -> (CompAddOpts, &'a [SmallBytes]) {
    let mut opts = CompAddOpts::default();
    let mut i = 0usize;
    while i < args.len() {
        let b = args[i].as_bytes();
        if b == b"--" || b == b"-" {
            i += 1;
            break;
        }
        if !b.starts_with(b"-") || b.len() == 1 {
            break;
        }
        let mut j = 1usize;
        while j < b.len() {
            let flag = b[j];
            j += 1;
            let take_opt_val =
                |args: &'a [SmallBytes], i: &mut usize, j: &mut usize| -> SmallBytes {
                    if *j < b.len() {
                        let val = SmallBytes::from_slice(&b[*j..]);
                        *j = b.len();
                        val
                    } else if *i + 1 < args.len() {
                        *i += 1;
                        args[*i].clone()
                    } else {
                        SmallBytes::empty()
                    }
                };
            match flag {
                b'P' => opts.prefix = take_opt_val(args, &mut i, &mut j),
                b'S' => {
                    opts.suffix = take_opt_val(args, &mut i, &mut j);
                    opts.explicit_suffix = true;
                }
                b'p' => opts.hpre = take_opt_val(args, &mut i, &mut j),
                b's' => opts.hsuf = take_opt_val(args, &mut i, &mut j),
                b'i' => opts.ipre = Some(take_opt_val(args, &mut i, &mut j)),
                b'I' => opts.isuf = Some(take_opt_val(args, &mut i, &mut j)),
                b'J' => {
                    opts.group = take_opt_val(args, &mut i, &mut j);
                    opts.group_unsorted = false;
                }
                b'V' => {
                    opts.group = take_opt_val(args, &mut i, &mut j);
                    opts.group_unsorted = true;
                }
                b'X' => opts.explanation = Some(take_opt_val(args, &mut i, &mut j)),
                b'x' => opts.message = Some(take_opt_val(args, &mut i, &mut j)),
                b'd' => opts.disp_array = Some(take_opt_val(args, &mut i, &mut j)),
                b'F' => opts.ignored_array = Some(take_opt_val(args, &mut i, &mut j)),
                b'W' => opts.file_prefix = take_opt_val(args, &mut i, &mut j),
                b'M' => opts.match_spec = Some(take_opt_val(args, &mut i, &mut j)),
                b'O' => opts.out_matches_var = Some(take_opt_val(args, &mut i, &mut j)),
                b'A' => opts.out_array_var = Some(take_opt_val(args, &mut i, &mut j)),
                b'D' => opts.delete_array_var = Some(take_opt_val(args, &mut i, &mut j)),
                b'r' | b'R' => {
                    let _ = take_opt_val(args, &mut i, &mut j);
                }
                b'E' => {
                    let v = take_opt_val(args, &mut i, &mut j);
                    opts.empty_count = std::str::from_utf8(v.as_bytes())
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                }
                b'o' => {
                    // `-o` takes an optional attached argument (e.g. `-onum,rev`) OR next arg if it's a sort keyword (`-o match` / `-o nosort`).
                    if j < b.len() {
                        opts.sort_specs.push(SmallBytes::from_slice(&b[j..]));
                        j = b.len();
                    } else if i + 1 < args.len() && is_sort_spec_arg(args[i + 1].as_bytes()) {
                        i += 1;
                        opts.sort_specs.push(args[i].clone());
                    } else {
                        opts.sort_specs.push(SmallBytes::empty());
                    }
                }
                b'l' => opts.list_one_per_line = true,
                b'Q' => opts.no_quote = true,
                b'f' => opts.is_file = true,
                b'q' => opts.auto_remove_suffix = true,
                b'n' => opts.hidden = true,
                b'U' => opts.unmatched = true,
                b'a' => opts.array_names = true,
                b'k' => opts.assoc_keys = true,
                b'1' => opts.dedup_1 = true,
                b'2' => opts.dedup_2 = true,
                b'C' | b'e' => {}
                _ => {}
            }
        }
        i += 1;
    }
    (opts, &args[i..])
}

fn is_sort_spec_arg(b: &[u8]) -> bool {
    let s = String::from_utf8_lossy(b);
    s.split(',').all(|tok| {
        matches!(
            tok.trim(),
            "match" | "order" | "size" | "num" | "numeric" | "rev" | "reverse" | "nosort" | "all"
        )
    })
}
