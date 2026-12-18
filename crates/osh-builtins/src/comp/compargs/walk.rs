//! Per-set command-line walker for `comparguments -i`.

use osh_core::SmallBytes;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::comp_state::CompArgumentsState;
use rustc_hash::{FxHashMap, FxHashSet};

use super::opts::{collect_options, match_attached_opt_in_prefix, push_unique_arg};
use super::spec::{CaArg, CaDef, OptArgMode};
use crate::comp::match_spec::{match_candidate, parse_match_specs};

/// Option index `(set_idx, opt_idx)` within `CaDef::sets`.
pub(super) type OptRef = (usize, usize);

/// Active option-argument state while walking command-line words.
#[derive(Clone)]
enum PendingOptArg {
    Fixed {
        opt_ref: OptRef,
        opt_name: SmallBytes,
        arg_idx: usize,
    },
    VarLen {
        opt_ref: OptRef,
        opt_name: SmallBytes,
        arg_idx: usize,
        start_word_idx: usize,
    },
}

/// Evaluation state for one set view (either root set 0 alone, or common set 0 + named set `S`).
#[derive(Clone)]
pub(super) struct SetWalk {
    pub(super) set_idx: usize,
    pub(super) active: bool,
    pub(super) opts_ended: bool,
    pub(super) excl_all_opts: bool,
    pub(super) excl_all_args: bool,
    pub(super) excl_rest_arg: bool,
    pub(super) excl_pos_args: FxHashSet<usize>,
    pub(super) excl_opts: FxHashSet<SmallBytes>,
    pub(super) excl_groups: FxHashSet<(usize, usize)>,
    pub(super) excl_set_opts: FxHashSet<usize>,
    pub(super) excl_set_args: FxHashSet<usize>,
    pub(super) excl_set_rest: FxHashSet<usize>,
    pub(super) excl_set_pos: FxHashSet<(usize, usize)>,
    pub(super) excl_set_opt_names: FxHashSet<(usize, SmallBytes)>,
    pub(super) excl_grp_opts: FxHashSet<(usize, usize)>,
    pub(super) excl_grp_args: FxHashSet<(usize, usize)>,
    pub(super) excl_grp_rest: FxHashSet<(usize, usize)>,
    pub(super) excl_grp_pos: FxHashSet<(usize, usize, usize)>,
    pub(super) excl_grp_opt_names: FxHashSet<(usize, usize, SmallBytes)>,
    pub(super) used_opts: FxHashSet<SmallBytes>,
    pending_arg: Option<PendingOptArg>,
    next_normal_pos: usize,
    rest_start_word: Option<usize>,
    last_opt_end_word: usize,
    normarg_idx: Option<usize>,
    line_args: Vec<SmallBytes>,
    opt_args: FxHashMap<SmallBytes, Vec<SmallBytes>>,
}

impl SetWalk {
    fn new(set_idx: usize) -> Self {
        Self {
            set_idx,
            active: true,
            opts_ended: false,
            excl_all_opts: false,
            excl_all_args: false,
            excl_rest_arg: false,
            excl_pos_args: FxHashSet::default(),
            excl_opts: FxHashSet::default(),
            excl_groups: FxHashSet::default(),
            excl_set_opts: FxHashSet::default(),
            excl_set_args: FxHashSet::default(),
            excl_set_rest: FxHashSet::default(),
            excl_set_pos: FxHashSet::default(),
            excl_set_opt_names: FxHashSet::default(),
            excl_grp_opts: FxHashSet::default(),
            excl_grp_args: FxHashSet::default(),
            excl_grp_rest: FxHashSet::default(),
            excl_grp_pos: FxHashSet::default(),
            excl_grp_opt_names: FxHashSet::default(),
            used_opts: FxHashSet::default(),
            pending_arg: None,
            next_normal_pos: 1,
            rest_start_word: None,
            last_opt_end_word: 0,
            normarg_idx: None,
            line_args: Vec::new(),
            opt_args: FxHashMap::default(),
        }
    }

    pub(super) fn visible_sets(&self) -> impl Iterator<Item = usize> {
        let s = self.set_idx;
        (0..=0).chain((s != 0).then_some(s))
    }

    fn has_any_normal_args(&self, def: &CaDef) -> bool {
        self.visible_sets().any(|si| {
            let st = &def.sets[si];
            !st.pos_args.is_empty() || st.rest_arg.is_some()
        })
    }

    pub(super) fn lookup_exact_opt(&self, def: &CaDef, word: &[u8]) -> Option<OptRef> {
        let match_specs = if def.matcher.is_empty() {
            Vec::new()
        } else {
            parse_match_specs(def.matcher.as_bytes())
                .map(|m| m.specs)
                .unwrap_or_default()
        };
        // Prefer named set over common set 0 when both define the option, and prefer non-excluded.
        let mut fallback = None;
        let vis: Vec<usize> = self.visible_sets().collect();
        for si in vis.into_iter().rev() {
            for (oi, opt) in def.sets[si].opts.iter().enumerate() {
                let exact = opt.name.as_bytes() == word
                    || (!match_specs.is_empty()
                        && match_candidate(word, b"", opt.name.as_bytes(), &match_specs)
                            .is_some_and(|m| m.matched_word.len() == opt.name.len()));
                if exact {
                    if !self.is_opt_excluded(def, si, opt) {
                        return Some((si, oi));
                    }
                    if fallback.is_none() {
                        fallback = Some((si, oi));
                    }
                }
            }
        }
        fallback
    }

    fn opt_exists_in_other_set(&self, def: &CaDef, word: &[u8]) -> bool {
        if self.set_idx == 0 {
            return false;
        }
        for (si, st) in def.sets.iter().enumerate().skip(1) {
            if si == self.set_idx {
                continue;
            }
            if st.opts.iter().any(|o| {
                o.name.as_bytes() == word
                    || (matches!(o.arg_mode, OptArgMode::OptEqual | OptArgMode::MandEqual)
                        && word.starts_with(o.name.as_bytes())
                        && word.get(o.name.len()) == Some(&b'='))
            }) {
                return true;
            }
        }
        false
    }

    fn consume_word(
        &mut self,
        def: &CaDef,
        w: &[u8],
        word_idx: usize,
        stop_pat: Option<&osh_pattern::Pattern>,
    ) {
        if !self.active {
            return;
        }

        // 1. Variable-length option arg (`:*pat:...`).
        if let Some(PendingOptArg::VarLen {
            opt_ref: (si, oi),
            ref opt_name,
            arg_idx,
            ..
        }) = self.pending_arg.clone()
        {
            self.last_opt_end_word = word_idx;
            let arg = &def.sets[si].opts[oi].args[arg_idx];
            if let Some(ref pat) = arg.stop_pat {
                let compiled = compile_pattern_bytes(pat.as_bytes(), PatternOpts::default());
                if compiled.is_match(w) {
                    self.pending_arg = None;
                    return;
                }
            }
            self.opt_args
                .entry(opt_name.clone())
                .or_default()
                .push(SmallBytes::from_slice(w));
            return;
        }

        // 2. Mandatory / optional option arg.
        if let Some(PendingOptArg::Fixed {
            opt_ref: (si, oi),
            ref opt_name,
            arg_idx,
        }) = self.pending_arg.clone()
        {
            let opt = &def.sets[si].opts[oi];
            let arg = &opt.args[arg_idx];
            if !arg.optional {
                self.last_opt_end_word = word_idx;
                self.opt_args
                    .entry(opt_name.clone())
                    .or_default()
                    .push(SmallBytes::from_slice(w));
                // Match Zsh 5.9.2 quirk (Y03 line 644): if an option-arg word itself matches
                // another known option, its exclusions still fire on the walk.
                if let Some((osi, ooi)) = self.lookup_exact_opt(def, w) {
                    let other = &def.sets[osi].opts[ooi];
                    self.used_opts.insert(other.name.clone());
                    self.apply_exclusions(
                        def,
                        osi,
                        other.group_idx,
                        &other.exclusions,
                        other.explicit_empty_excl,
                        None,
                    );
                }
                if arg_idx + 1 < opt.args.len() {
                    self.pending_arg =
                        Some(next_pending_for(def, (si, oi), arg_idx + 1, word_idx + 1));
                } else {
                    self.pending_arg = None;
                }
                return;
            }
            let is_opt_word = !self.opts_ended
                && (self.lookup_exact_opt(def, w).is_some()
                    || (def.no_opts_after_ddash && w == b"--"));
            if is_opt_word {
                self.pending_arg = None;
            } else {
                self.last_opt_end_word = word_idx;
                self.opt_args
                    .entry(opt_name.clone())
                    .or_default()
                    .push(SmallBytes::from_slice(w));
                self.pending_arg = None;
                return;
            }
        }

        // 3. `--` option terminator under `-S`.
        if !self.opts_ended && def.no_opts_after_ddash && w == b"--" {
            self.opts_ended = true;
            self.last_opt_end_word = word_idx;
            return;
        }

        // 4. Known option matching (exact, `=val`, direct attached, or `-s` stacked).
        if !self.opts_ended && self.try_consume_option_word(def, w, word_idx) {
            self.last_opt_end_word = word_idx;
            return;
        }

        // 5. Foreign option belonging to ANOTHER named set disables this set!
        if !self.opts_ended && self.opt_exists_in_other_set(def, w) {
            self.active = false;
            return;
        }

        // 6. `-A <pattern>` handling on unrecognized words.
        if !self.opts_ended
            && let Some(pat) = stop_pat
        {
            if pat.is_match(w) {
                return;
            }
            self.opts_ended = true;
        }

        // 7. Unrecognized word when NO normal args exist in this set:
        //    - If it looks like an option (`-*`/`+*`), ignore it (Y03 line 149).
        //    - Otherwise it invalidates this walk (Y03 line 263 -> `comparguments -i` returns 1).
        if !self.has_any_normal_args(def) {
            if !(w.starts_with(b"-") || w.starts_with(b"+")) {
                self.active = false;
            }
            return;
        }

        // 8. Consume as a normal positional or rest argument.
        self.consume_normal_arg(def, w, word_idx);
    }

    fn try_consume_option_word(&mut self, def: &CaDef, w: &[u8], word_idx: usize) -> bool {
        // 4a. Exact option name match.
        if let Some((si, oi)) = self.lookup_exact_opt(def, w) {
            self.activate_option(def, (si, oi), None, word_idx);
            return true;
        }

        // 4b. `--opt=val` (OptEqual / MandEqual).
        if let Some(eq) = w.iter().position(|&b| b == b'=') {
            let head = &w[..eq];
            let val = &w[eq + 1..];
            if let Some((si, oi)) = self.lookup_exact_opt(def, head) {
                let mode = def.sets[si].opts[oi].arg_mode;
                if matches!(mode, OptArgMode::OptEqual | OptArgMode::MandEqual) {
                    self.activate_option(def, (si, oi), Some(val), word_idx);
                    return true;
                }
            }
        }

        // 4c. Direct attached arg (`-a+`, `-a-`, or `-a=` with `-s`).
        let vis: Vec<usize> = self.visible_sets().collect();
        for si in vis.iter().copied().rev() {
            for (oi, opt) in def.sets[si].opts.iter().enumerate() {
                let allow_direct = matches!(
                    opt.arg_mode,
                    OptArgMode::DirectOrNext | OptArgMode::DirectOnly
                ) || (def.single_letter && opt.arg_mode == OptArgMode::OptEqual);
                if allow_direct && w.len() > opt.name.len() && w.starts_with(opt.name.as_bytes()) {
                    let val = &w[opt.name.len()..];
                    self.activate_option(def, (si, oi), Some(val), word_idx);
                    return true;
                }
            }
        }

        // 4d. Single-letter option stacking (`-s`, e.g. `-ab`, `-ad`, `-abval`).
        if def.single_letter && w.len() >= 3 && matches!(w[0], b'-' | b'+') && w[1] != w[0] {
            let sign = w[0];
            let mut parsed: Vec<(OptRef, Option<&[u8]>)> = Vec::new();
            let mut pos = 1usize;
            let mut ok = true;
            while pos < w.len() {
                let probe = [sign, w[pos]];
                let Some((si, oi)) = self.lookup_exact_opt(def, &probe) else {
                    ok = false;
                    break;
                };
                let opt = &def.sets[si].opts[oi];
                let takes_direct = !opt.args.is_empty()
                    && matches!(
                        opt.arg_mode,
                        OptArgMode::DirectOrNext | OptArgMode::DirectOnly | OptArgMode::OptEqual
                    );
                if takes_direct && pos + 1 < w.len() {
                    let mut val = &w[pos + 1..];
                    if opt.arg_mode == OptArgMode::OptEqual && val.starts_with(b"=") {
                        val = &val[1..];
                    }
                    parsed.push(((si, oi), Some(val)));
                    break;
                }
                parsed.push(((si, oi), None));
                pos += 1;
            }
            if ok && !parsed.is_empty() {
                for (oref, attached) in parsed {
                    self.activate_option(def, oref, attached, word_idx);
                }
                return true;
            }
        }

        false
    }

    fn activate_option(
        &mut self,
        def: &CaDef,
        (si, oi): OptRef,
        attached_val: Option<&[u8]>,
        word_idx: usize,
    ) {
        let opt = &def.sets[si].opts[oi];
        let name = opt.name.clone();
        self.used_opts.insert(name.clone());
        let entry = self.opt_args.entry(name).or_default();
        if let Some(v) = attached_val {
            entry.push(SmallBytes::from_slice(v));
        }
        self.apply_exclusions(
            def,
            si,
            opt.group_idx,
            &opt.exclusions,
            opt.explicit_empty_excl,
            None,
        );

        let next_arg_idx = usize::from(attached_val.is_some());
        if next_arg_idx < opt.args.len() {
            let can_follow_in_next =
                !matches!(opt.arg_mode, OptArgMode::DirectOnly | OptArgMode::MandEqual)
                    || attached_val.is_some();
            if can_follow_in_next {
                self.pending_arg =
                    Some(next_pending_for(def, (si, oi), next_arg_idx, word_idx + 1));
            }
        }
    }

    fn consume_normal_arg(&mut self, def: &CaDef, w: &[u8], word_idx: usize) {
        if self.normarg_idx.is_none() {
            self.normarg_idx = Some(word_idx + 1); // 1-based `$words` index
        }
        self.line_args.push(SmallBytes::from_slice(w));
        let cur_pos = self.next_normal_pos;

        let mut matched_arg: Option<(usize, CaArg)> = None;
        let vis: Vec<usize> = self.visible_sets().collect();
        for si in vis.iter().copied().rev() {
            if let Some(a) = def.sets[si]
                .pos_args
                .iter()
                .find(|a| a.pos == Some(cur_pos) && !self.is_arg_excluded(si, a))
            {
                matched_arg = Some((si, a.clone()));
                break;
            }
        }
        if matched_arg.is_none() {
            for si in vis.iter().copied().rev() {
                if let Some(ref a) = def.sets[si].rest_arg
                    && !self.is_arg_excluded(si, a)
                {
                    if self.rest_start_word.is_none() {
                        self.rest_start_word = Some(word_idx);
                    }
                    // Both `*::` (rest_mode 2) and `*:::` (rest_mode 3) stop option parsing once entered.
                    if a.rest_mode >= 2 {
                        self.opts_ended = true;
                    }
                    matched_arg = Some((si, a.clone()));
                    break;
                }
            }
        }

        if let Some((si, arg)) = matched_arg {
            self.apply_exclusions(
                def,
                si,
                arg.group_idx,
                &arg.exclusions,
                arg.explicit_empty_excl,
                None,
            );
        }
        self.next_normal_pos += 1;
    }

    fn current_normal_args<'a>(&self, def: &'a CaDef) -> Vec<(usize, &'a CaArg)> {
        let mut out = Vec::new();
        let cur_pos = self.next_normal_pos;
        for si in self.visible_sets() {
            let mut found_pos = false;
            for a in &def.sets[si].pos_args {
                if a.pos == Some(cur_pos) && !self.is_arg_excluded(si, a) {
                    out.push((si, a));
                    found_pos = true;
                }
            }
            if !found_pos
                && let Some(ref r) = def.sets[si].rest_arg
                && !self.is_arg_excluded(si, r)
            {
                out.push((si, r));
            }
        }
        out
    }
}

fn next_pending_for(
    def: &CaDef,
    (si, oi): OptRef,
    arg_idx: usize,
    start_word_idx: usize,
) -> PendingOptArg {
    let opt = &def.sets[si].opts[oi];
    if opt.args[arg_idx].stop_pat.is_some() {
        PendingOptArg::VarLen {
            opt_ref: (si, oi),
            opt_name: opt.name.clone(),
            arg_idx,
            start_word_idx,
        }
    } else {
        PendingOptArg::Fixed {
            opt_ref: (si, oi),
            opt_name: opt.name.clone(),
            arg_idx,
        }
    }
}

/// Walks `words` at 1-based `current` against `def` and builds [`CompArgumentsState`].
pub(crate) fn evaluate_comparguments(
    def: &CaDef,
    words: &[SmallBytes],
    current: usize,
    prefix: &[u8],
    allow_opt_with_arg: bool,
) -> CompArgumentsState {
    let cur_idx = current.saturating_sub(1); // 0-based index in `words`
    let stop_pat = def
        .stop_pattern
        .as_ref()
        .map(|p| compile_pattern_bytes(p.as_bytes(), PatternOpts::default()));

    let mut walks: Vec<SetWalk> = if def.sets.len() == 1 {
        vec![SetWalk::new(0)]
    } else {
        (1..def.sets.len()).map(SetWalk::new).collect()
    };

    // Walk all words strictly before the cursor (`1..cur_idx`).
    for (idx, w) in words.iter().enumerate().skip(1) {
        if idx >= cur_idx {
            break;
        }
        for walk in &mut walks {
            walk.consume_word(def, w.as_bytes(), idx, stop_pat.as_ref());
        }
    }

    let mut out = CompArgumentsState {
        matcher: def.matcher.clone(),
        ..CompArgumentsState::default()
    };

    // Populate `-L` lookup table for every option that has >= 1 argument.
    for st in &def.sets {
        for opt in &st.opts {
            if let Some(a0) = opt.args.first() {
                let subc = SmallBytes::from(format!(
                    "option-{}-1",
                    String::from_utf8_lossy(opt.name.as_bytes())
                ));
                out.opt_first_arg
                    .entry(opt.name.clone())
                    .or_insert_with(|| (a0.message.clone(), a0.action.clone(), subc));
            }
        }
    }

    let active_walks: Vec<&SetWalk> = walks.iter().filter(|w| w.active).collect();
    if active_walks.is_empty() {
        out.init_failed = true;
        return out;
    }

    out.has_normal_args = active_walks.iter().any(|w| w.has_any_normal_args(def));

    // Merge `-W` (`line_args`, `opt_args`) and `-n` (`normarg_idx`) from the first active walk.
    let primary = active_walks[0];
    out.line_args = primary.line_args.clone();
    out.opt_args = primary.opt_args.clone();
    out.normarg_idx = primary.normarg_idx;

    // 1. Check if any active walk is completing a pending option argument at `cur_idx`.
    let mut in_mandatory_opt_arg = false;
    let mut in_optional_opt_arg = false;
    for w in &active_walks {
        match w.pending_arg {
            Some(PendingOptArg::VarLen {
                opt_ref: (si, oi),
                arg_idx,
                start_word_idx,
                ..
            }) => {
                in_mandatory_opt_arg = true;
                let opt = &def.sets[si].opts[oi];
                let arg = &opt.args[arg_idx];
                push_unique_arg(
                    &mut out,
                    &arg.message,
                    &arg.action,
                    format!(
                        "option-{}-{}",
                        String::from_utf8_lossy(opt.name.as_bytes()),
                        arg_idx + 1
                    ),
                );
                if arg.rest_mode >= 2 {
                    let mut end_idx = words.len();
                    if let Some(ref pat) = arg.stop_pat {
                        let compiled =
                            compile_pattern_bytes(pat.as_bytes(), PatternOpts::default());
                        for (wi, wd) in words.iter().enumerate().skip(start_word_idx) {
                            if wi >= cur_idx && compiled.is_match(wd.as_bytes()) {
                                end_idx = wi + 1;
                                break;
                            }
                        }
                    }
                    out.words_slice = Some((start_word_idx, end_idx.max(cur_idx + 1)));
                }
            }
            Some(PendingOptArg::Fixed {
                opt_ref: (si, oi),
                arg_idx,
                ..
            }) => {
                let opt = &def.sets[si].opts[oi];
                let arg = &opt.args[arg_idx];
                if arg.optional {
                    in_optional_opt_arg = true;
                } else {
                    in_mandatory_opt_arg = true;
                }
                push_unique_arg(
                    &mut out,
                    &arg.message,
                    &arg.action,
                    format!(
                        "option-{}-{}",
                        String::from_utf8_lossy(opt.name.as_bytes()),
                        arg_idx + 1
                    ),
                );
            }
            None => {}
        }
    }

    if in_mandatory_opt_arg {
        out.allow_opts = false;
        return out;
    }

    // 2. Check if `PREFIX` itself contains a direct/equals-attached option argument (`-a1`, `-a`, `--opt=1`).
    if !prefix.is_empty()
        && let Some(attached) =
            match_attached_opt_in_prefix(def, &active_walks, prefix, allow_opt_with_arg)
    {
        out.prefix_strip_len = attached.strip_len;
        push_unique_arg(
            &mut out,
            &attached.message,
            &attached.action,
            format!(
                "option-{}-1",
                String::from_utf8_lossy(attached.opt_name.as_bytes())
            ),
        );
        if attached.also_opts {
            // `-W`: allow other options (including `-s` stacking on `prefix`) alongside direct arg.
            collect_options(def, &active_walks, prefix, &mut out);
        } else {
            out.allow_opts = false;
        }
        return out;
    }

    // 3. Collect active normal positional/rest arguments across active sets (Zsh reverse set order).
    let mut rest_slice_mode = 0u8;
    let mut rest_start = cur_idx;
    let mut normal_any_opts_allowed = false;

    for w in active_walks.iter().rev() {
        if !w.opts_ended {
            normal_any_opts_allowed = true;
        }
        for (si, arg) in w.current_normal_args(def) {
            let set_prefix = if si != 0 && !def.sets[si].name.is_empty() {
                format!("{}-", String::from_utf8_lossy(def.sets[si].name.as_bytes()))
            } else {
                String::new()
            };
            let subc = match arg.pos {
                Some(p) => format!("{set_prefix}argument-{p}"),
                None => {
                    if arg.rest_mode > rest_slice_mode {
                        rest_slice_mode = arg.rest_mode;
                        rest_start = if arg.rest_mode == 2 {
                            // `*::` narrows `$words` starting after the last recognized option word.
                            (w.last_opt_end_word + 1).min(cur_idx)
                        } else {
                            // `*:::` narrows `$words` starting at the first rest-spec word.
                            w.rest_start_word.unwrap_or(cur_idx)
                        };
                    }
                    format!("{set_prefix}argument-rest")
                }
            };
            push_unique_arg(&mut out, &arg.message, &arg.action, subc);
        }
    }

    if rest_slice_mode >= 2 {
        out.words_slice = Some((rest_start, words.len()));
    }
    if rest_slice_mode >= 3 {
        normal_any_opts_allowed = false;
    }

    // 4. Collect available options for `-O` (and `-s` stacking mode).
    if normal_any_opts_allowed || in_optional_opt_arg {
        let opt_walks: Vec<&SetWalk> = active_walks
            .iter()
            .copied()
            .filter(|w| !w.opts_ended)
            .collect();
        if !opt_walks.is_empty() {
            collect_options(def, &opt_walks, prefix, &mut out);
        }
    }

    out
}
