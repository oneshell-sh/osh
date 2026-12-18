//! Specification parser (`CaDef`) for Zsh `comparguments -i`.
//!
//! Parses option specs (`[*][!]<opt>[+|-|=|=-][desc][:arg...]`), positional and rest
//! argument specs (`[n|*]:[:[:]]<msg>[:<act>]`), exclusion lists `(...)`, mutually
//! exclusive sets (`- name` / `- (name)`), and named groups (`+ name` / `+ (name)`).

use osh_core::SmallBytes;

/// How an option's first argument attaches to the option word.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum OptArgMode {
    /// Option takes no arguments, or its argument appears in the next word (`-a val`).
    Next,
    /// Argument may follow directly or in the next word (`-a+`).
    DirectOrNext,
    /// Argument must follow directly in the same word (`-a-`).
    DirectOnly,
    /// Argument follows `=` or next word (`-a=`; with `-s`, also direct `-aval`).
    OptEqual,
    /// Argument must follow `=` in the same word (`-a=-`).
    MandEqual,
}

/// One parsed argument spec (either an option argument or a positional/rest normal argument).
#[derive(Clone, Debug)]
pub(crate) struct CaArg {
    /// For normal args: `Some(1..)` for positional, `None` for rest `*`.
    /// For option args: 1-based index within the option's arg list.
    pub pos: Option<usize>,
    /// True for optional args (`::msg:act`).
    pub optional: bool,
    /// Rest-arg colon mode (`1` = `*:`, `2` = `*::`, `3` = `*:::`; also `1`/`2`/`3` for `:*pat:`).
    pub rest_mode: u8,
    /// Termination pattern for variable-length option args (`:*pat:msg:act`).
    pub stop_pat: Option<SmallBytes>,
    pub message: SmallBytes,
    pub action: SmallBytes,
    pub exclusions: Vec<SmallBytes>,
    pub explicit_empty_excl: bool,
    pub group_idx: usize,
}

/// One parsed option spec inside a set/group.
#[derive(Clone, Debug)]
pub(crate) struct CaOpt {
    pub name: SmallBytes,
    pub arg_mode: OptArgMode,
    pub repeatable: bool,
    pub hidden: bool,
    pub desc: SmallBytes,
    pub exclusions: Vec<SmallBytes>,
    pub explicit_empty_excl: bool,
    pub group_idx: usize,
    pub args: Vec<CaArg>,
}

/// A named group (`+ name` or `+ (name)`) inside a [`CaSet`].
#[derive(Clone, Debug)]
pub(crate) struct CaGroup {
    pub name: SmallBytes,
    pub internal_excl: bool,
}

/// A set (`set 0` = common root, or named `- name` / `- (name)`).
#[derive(Clone, Debug)]
pub(crate) struct CaSet {
    pub name: SmallBytes,
    pub internal_excl: bool,
    pub groups: Vec<CaGroup>,
    pub opts: Vec<CaOpt>,
    pub pos_args: Vec<CaArg>,
    pub rest_arg: Option<CaArg>,
    pub next_pos: usize,
}

impl CaSet {
    fn new(name: SmallBytes, internal_excl: bool) -> Self {
        Self {
            name,
            internal_excl,
            groups: vec![CaGroup {
                name: SmallBytes::empty(),
                internal_excl: false,
            }],
            opts: Vec::new(),
            pos_args: Vec::new(),
            rest_arg: None,
            next_pos: 1,
        }
    }

    fn group_or_insert(&mut self, name: &[u8], internal_excl: bool) -> usize {
        if let Some(idx) = self.groups.iter().position(|g| g.name.as_bytes() == name) {
            self.groups[idx].internal_excl |= internal_excl;
            return idx;
        }
        let idx = self.groups.len();
        self.groups.push(CaGroup {
            name: SmallBytes::from_slice(name),
            internal_excl,
        });
        idx
    }
}

/// Full compiled `comparguments -i` specification definition.
#[derive(Clone, Debug)]
pub(crate) struct CaDef {
    pub single_letter: bool,
    pub no_opts_after_ddash: bool,
    pub stop_pattern: Option<SmallBytes>,
    pub matcher: SmallBytes,
    pub auto_desc: SmallBytes,
    pub sets: Vec<CaSet>,
}

impl CaDef {
    /// Resolves a raw exclusion token against known set/group names.
    ///
    /// Matches Zsh `computil.c` rules:
    /// - Exact set name -> excludes entire set.
    /// - Exact group name -> excludes entire group.
    /// - `<prefix>-<target>` where `<target>` starts with `-`, `+`, `:`, `*`, or ASCII digit
    ///   (or `<prefix>` is a known set/group name) -> scoped exclusion.
    /// - Otherwise global target (`-`, `:`, `*`, `<num>`, `-opt`, `+opt`).
    #[must_use]
    pub(crate) fn classify_excl<'a>(&self, tok: &'a [u8]) -> ExclTarget<'a> {
        if tok == b"-" {
            return ExclTarget::Global(ExclItem::AllOpts);
        }
        if tok == b":" {
            return ExclTarget::Global(ExclItem::AllArgs);
        }
        if tok == b"*" {
            return ExclTarget::Global(ExclItem::RestArg);
        }
        if !tok.is_empty()
            && tok.iter().all(u8::is_ascii_digit)
            && let Ok(n) = std::str::from_utf8(tok).unwrap_or("").parse::<usize>()
        {
            return ExclTarget::Global(ExclItem::PosArg(n));
        }
        if tok.starts_with(b"-") || tok.starts_with(b"+") {
            return ExclTarget::Global(ExclItem::Opt(tok));
        }

        // Check for `<scope>-<item>` where `<item>` begins with `-`, `+`, `:`, `*`, or digit.
        if let Some(split) = find_scoped_excl_split(tok) {
            let scope = &tok[..split];
            let item = &tok[split + 1..];
            if let Some(parsed) = parse_excl_item(item) {
                return ExclTarget::Scoped {
                    scope,
                    item: parsed,
                };
            }
        }

        // Exact set or group name (including names containing `-` like `set-a`, `grp-`).
        if self.has_set_or_group(tok) {
            return ExclTarget::WholeScope(tok);
        }

        // Fallback: `<scope>-<rest>` when `<scope>` is a known set/group name (e.g. `set-c`).
        for (i, &b) in tok.iter().enumerate() {
            if b == b'-' && i > 0 && self.has_set_or_group(&tok[..i]) {
                let scope = &tok[..i];
                let tail = &tok[i + 1..];
                if let Some(parsed) = parse_excl_item(tail) {
                    return ExclTarget::Scoped {
                        scope,
                        item: parsed,
                    };
                }
                return ExclTarget::Scoped {
                    scope,
                    item: ExclItem::Opt(tail),
                };
            }
        }

        ExclTarget::WholeScope(tok)
    }

    fn has_set_or_group(&self, name: &[u8]) -> bool {
        if name.is_empty() {
            return false;
        }
        self.sets.iter().any(|s| {
            s.name.as_bytes() == name || s.groups.iter().any(|g| g.name.as_bytes() == name)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExclItem<'a> {
    AllOpts,
    AllArgs,
    RestArg,
    PosArg(usize),
    Opt(&'a [u8]),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExclTarget<'a> {
    Global(ExclItem<'a>),
    WholeScope(&'a [u8]),
    Scoped { scope: &'a [u8], item: ExclItem<'a> },
}

fn find_scoped_excl_split(tok: &[u8]) -> Option<usize> {
    for (i, &b) in tok.iter().enumerate() {
        if b == b'-' && i > 0 && i + 1 < tok.len() {
            let next = tok[i + 1];
            if matches!(next, b'-' | b'+' | b':' | b'*')
                || tok[i + 1..].iter().all(u8::is_ascii_digit)
            {
                return Some(i);
            }
        }
    }
    None
}

fn parse_excl_item(item: &[u8]) -> Option<ExclItem<'_>> {
    if item == b"-" {
        Some(ExclItem::AllOpts)
    } else if item == b":" {
        Some(ExclItem::AllArgs)
    } else if item == b"*" {
        Some(ExclItem::RestArg)
    } else if !item.is_empty() && item.iter().all(u8::is_ascii_digit) {
        std::str::from_utf8(item)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .map(ExclItem::PosArg)
    } else if item.starts_with(b"-") || item.starts_with(b"+") {
        Some(ExclItem::Opt(item))
    } else {
        None
    }
}

/// Parses `comparguments -i <autod> [flags...] [:] <specs...>` into a [`CaDef`].
pub(crate) fn parse_cadef(rest: &[SmallBytes], is_cap_i: bool) -> CaDef {
    let mut def = CaDef {
        single_letter: false,
        no_opts_after_ddash: false,
        stop_pattern: None,
        matcher: SmallBytes::empty(),
        auto_desc: SmallBytes::empty(),
        sets: vec![CaSet::new(SmallBytes::empty(), false)],
    };

    let mut idx = 0usize;
    if is_cap_i {
        // `-I <ign> <autod> ...`
        idx = 1;
    }
    if let Some(ad) = rest.get(idx) {
        def.auto_desc = ad.clone();
        idx += 1;
    }

    // Parse leading flags (`-s`, `-S`, `-A pat`, `-M matcher`, `-w`, `-W`, `-C`, `:`).
    while let Some(tok) = rest.get(idx).map(SmallBytes::as_bytes) {
        if tok == b":" {
            idx += 1;
            break;
        }
        if tok == b"-s" {
            def.single_letter = true;
            idx += 1;
        } else if tok == b"-S" {
            def.no_opts_after_ddash = true;
            idx += 1;
        } else if tok == b"-A" {
            if let Some(pat) = rest.get(idx + 1) {
                def.stop_pattern = Some(pat.clone());
                idx += 2;
            } else {
                idx += 1;
            }
        } else if tok.starts_with(b"-A") {
            def.stop_pattern = Some(SmallBytes::from_slice(&tok[2..]));
            idx += 1;
        } else if tok == b"-M" {
            if let Some(m) = rest.get(idx + 1) {
                def.matcher = m.clone();
                idx += 2;
            } else {
                idx += 1;
            }
        } else if tok.starts_with(b"-M") {
            def.matcher = SmallBytes::from_slice(&tok[2..]);
            idx += 1;
        } else if matches!(tok, b"-w" | b"-W" | b"-C") {
            idx += 1;
        } else {
            break;
        }
    }

    let mut cur_set = 0usize;
    let mut cur_grp = 0usize;

    while idx < rest.len() {
        let raw = rest[idx].as_bytes();
        // Set introducer: `- <name>` or `- (<name>)`
        if raw == b"-" && idx + 1 < rest.len() {
            let (sname, iexcl) = strip_paren_name(rest[idx + 1].as_bytes());
            cur_set = set_or_insert(&mut def.sets, sname, iexcl);
            cur_grp = 0;
            idx += 2;
            continue;
        }
        // Group introducer: `+ <name>` or `+ (<name>)` — always top-level in common set 0.
        if raw == b"+" && idx + 1 < rest.len() {
            let (gname, iexcl) = strip_paren_name(rest[idx + 1].as_bytes());
            cur_set = 0;
            cur_grp = def.sets[0].group_or_insert(gname, iexcl);
            idx += 2;
            continue;
        }

        parse_single_spec(&mut def.sets[cur_set], cur_grp, raw, &def.auto_desc);
        idx += 1;
    }

    def
}

fn set_or_insert(sets: &mut Vec<CaSet>, name: &[u8], internal_excl: bool) -> usize {
    if let Some(idx) = sets
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, s)| s.name.as_bytes() == name)
        .map(|(i, _)| i)
    {
        sets[idx].internal_excl |= internal_excl;
        return idx;
    }
    let idx = sets.len();
    sets.push(CaSet::new(SmallBytes::from_slice(name), internal_excl));
    idx
}

fn strip_paren_name(raw: &[u8]) -> (&[u8], bool) {
    if raw.len() >= 2 && raw[0] == b'(' && raw[raw.len() - 1] == b')' {
        (&raw[1..raw.len() - 1], true)
    } else {
        (raw, false)
    }
}

fn parse_single_spec(set: &mut CaSet, grp_idx: usize, raw: &[u8], auto_desc: &SmallBytes) {
    if raw.is_empty() {
        return;
    }
    let (exclusions, explicit_empty_excl, body) = parse_leading_exclusions(raw);
    if body.is_empty() {
        return;
    }

    // Check if this is a normal positional or rest argument spec.
    if is_arg_spec(body) {
        let arg =
            parse_normal_arg_spec(body, set.next_pos, exclusions, explicit_empty_excl, grp_idx);
        if let Some(p) = arg.pos {
            set.next_pos = set.next_pos.max(p + 1);
            set.pos_args.push(arg);
        } else {
            set.rest_arg = Some(arg);
        }
        return;
    }

    // Otherwise parse an option spec (possibly expanding `-+opt` / `+-opt` into two options).
    let opts = parse_opt_spec(body, exclusions, explicit_empty_excl, grp_idx, auto_desc);
    set.opts.extend(opts);
}

fn parse_leading_exclusions(raw: &[u8]) -> (Vec<SmallBytes>, bool, &[u8]) {
    if raw.first() != Some(&b'(') {
        return (Vec::new(), false, raw);
    }
    let Some(close) = raw[1..].iter().position(|&b| b == b')').map(|p| p + 1) else {
        return (Vec::new(), false, raw);
    };
    let inner = &raw[1..close];
    let tokens: Vec<SmallBytes> = inner
        .split(u8::is_ascii_whitespace)
        .filter(|s| !s.is_empty())
        .map(SmallBytes::from_slice)
        .collect();
    let explicit_empty = tokens.is_empty();
    (tokens, explicit_empty, &raw[close + 1..])
}

fn is_arg_spec(body: &[u8]) -> bool {
    if body.starts_with(b":") || body.starts_with(b"*:") {
        return true;
    }
    let digits = body.iter().take_while(|b| b.is_ascii_digit()).count();
    digits > 0 && body.get(digits) == Some(&b':')
}

fn parse_normal_arg_spec(
    body: &[u8],
    next_pos: usize,
    exclusions: Vec<SmallBytes>,
    explicit_empty_excl: bool,
    group_idx: usize,
) -> CaArg {
    let colon = body.iter().position(|&b| b == b':').unwrap_or(body.len());
    let head = &body[..colon];
    let mut after = &body[(colon + 1).min(body.len())..];

    let mut colons = 1u8;
    while after.starts_with(b":") && colons < 3 {
        colons += 1;
        after = &after[1..];
    }

    let (pos, optional, rest_mode) = if head == b"*" {
        (None, false, colons)
    } else if head.is_empty() {
        (Some(next_pos), colons >= 2, 0)
    } else {
        let p = std::str::from_utf8(head)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(next_pos);
        (Some(p), colons >= 2, 0)
    };

    let (msg, act) = split_msg_and_action(after);
    CaArg {
        pos,
        optional,
        rest_mode,
        stop_pat: None,
        message: msg,
        action: act,
        exclusions,
        explicit_empty_excl,
        group_idx,
    }
}

fn parse_opt_spec(
    mut body: &[u8],
    exclusions: Vec<SmallBytes>,
    explicit_empty_excl: bool,
    group_idx: usize,
    auto_desc: &SmallBytes,
) -> Vec<CaOpt> {
    let mut repeatable = false;
    let mut hidden = false;
    loop {
        if body.starts_with(b"*") {
            repeatable = true;
            body = &body[1..];
        } else if body.starts_with(b"!") {
            hidden = true;
            body = &body[1..];
        } else {
            break;
        }
    }

    // Check dual `-+opt` or `+-opt` prefix (only when second char is NOT backslash-escaped).
    let (dual_prefix, opt_start) = if body.len() >= 3
        && ((body[0] == b'-' && body[1] == b'+') || (body[0] == b'+' && body[1] == b'-'))
    {
        (Some(body[0]), 2usize)
    } else {
        (None, 0usize)
    };

    let scan_slice = &body[opt_start..];
    let mut raw_name: Vec<(u8, bool)> = Vec::new(); // (byte, was_escaped)
    let mut i = 0usize;
    while i < scan_slice.len() {
        let b = scan_slice[i];
        if b == b'\\' && i + 1 < scan_slice.len() {
            raw_name.push((scan_slice[i + 1], true));
            i += 2;
        } else if b == b'[' || b == b':' {
            break;
        } else {
            raw_name.push((b, false));
            i += 1;
        }
    }

    // Optional `[description]`.
    let mut desc = SmallBytes::empty();
    if scan_slice.get(i) == Some(&b'[') {
        i += 1;
        let mut d = Vec::new();
        while i < scan_slice.len() {
            if scan_slice[i] == b'\\' && i + 1 < scan_slice.len() {
                d.push(scan_slice[i + 1]);
                i += 2;
            } else if scan_slice[i] == b']' {
                i += 1;
                break;
            } else {
                d.push(scan_slice[i]);
                i += 1;
            }
        }
        desc = SmallBytes::from(d);
    }

    // Parse 0 or more option-argument specs starting at `:`.
    let args = if scan_slice.get(i) == Some(&b':') {
        parse_opt_arg_chain(&scan_slice[i..], group_idx)
    } else {
        Vec::new()
    };

    // Determine attachment mode from unescaped trailing `+`, `-`, `=`, `=-` when args exist.
    let mut arg_mode = OptArgMode::Next;
    if !args.is_empty() && raw_name.len() >= 2 {
        let last = raw_name[raw_name.len() - 1];
        let prev = raw_name[raw_name.len() - 2];
        if prev == (b'=', false) && last == (b'-', false) && raw_name.len() >= 3 {
            arg_mode = OptArgMode::MandEqual;
            raw_name.truncate(raw_name.len() - 2);
        } else if last == (b'=', false) {
            arg_mode = OptArgMode::OptEqual;
            raw_name.pop();
        } else if last == (b'+', false) {
            arg_mode = OptArgMode::DirectOrNext;
            raw_name.pop();
        } else if last == (b'-', false) && raw_name.len() >= 3 {
            arg_mode = OptArgMode::DirectOnly;
            raw_name.pop();
        }
    }

    if desc.is_empty() && !auto_desc.is_empty() && !args.is_empty() {
        let ad = String::from_utf8_lossy(auto_desc.as_bytes());
        let first_msg = String::from_utf8_lossy(args[0].message.as_bytes());
        if !first_msg.is_empty() {
            desc = SmallBytes::from(ad.replace("%d", &first_msg));
        }
    }

    let base_bytes: Vec<u8> = raw_name.into_iter().map(|(b, _)| b).collect();
    if let Some(first_sign) = dual_prefix {
        let second_sign = if first_sign == b'-' { b'+' } else { b'-' };
        let mut n1 = Vec::with_capacity(base_bytes.len() + 1);
        n1.push(first_sign);
        n1.extend_from_slice(&base_bytes);
        let mut n2 = Vec::with_capacity(base_bytes.len() + 1);
        n2.push(second_sign);
        n2.extend_from_slice(&base_bytes);
        vec![
            CaOpt {
                name: SmallBytes::from(n1),
                arg_mode,
                repeatable,
                hidden,
                desc: desc.clone(),
                exclusions: exclusions.clone(),
                explicit_empty_excl,
                group_idx,
                args: args.clone(),
            },
            CaOpt {
                name: SmallBytes::from(n2),
                arg_mode,
                repeatable,
                hidden,
                desc,
                exclusions,
                explicit_empty_excl,
                group_idx,
                args,
            },
        ]
    } else {
        vec![CaOpt {
            name: SmallBytes::from(base_bytes),
            arg_mode,
            repeatable,
            hidden,
            desc,
            exclusions,
            explicit_empty_excl,
            group_idx,
            args,
        }]
    }
}

fn parse_opt_arg_chain(raw: &[u8], group_idx: usize) -> Vec<CaArg> {
    let mut args = Vec::new();
    let mut i = 0usize;
    let mut arg_num = 1usize;

    while i < raw.len() && raw[i] == b':' {
        i += 1;
        let mut optional = false;
        let mut stop_pat: Option<SmallBytes> = None;
        let mut rest_mode = 0u8;

        if raw.get(i) == Some(&b'*') {
            // Variable-length option arg: `:*<pat>[:[:[:]]]<msg>[:<act>]`
            i += 1;
            let mut pat = Vec::new();
            while i < raw.len() {
                if raw[i] == b'\\' && i + 1 < raw.len() {
                    pat.push(raw[i + 1]);
                    i += 2;
                } else if raw[i] == b':' {
                    break;
                } else {
                    pat.push(raw[i]);
                    i += 1;
                }
            }
            stop_pat = Some(SmallBytes::from(pat));
            rest_mode = 0;
            while raw.get(i) == Some(&b':') && rest_mode < 3 {
                rest_mode += 1;
                i += 1;
            }
        } else if raw.get(i) == Some(&b':') {
            optional = true;
            i += 1;
        }

        // Parse `<msg>` up to unescaped `:`.
        let mut msg = Vec::new();
        while i < raw.len() {
            if raw[i] == b'\\' && i + 1 < raw.len() {
                msg.push(raw[i + 1]);
                i += 2;
            } else if raw[i] == b':' {
                break;
            } else {
                msg.push(raw[i]);
                i += 1;
            }
        }

        // Parse optional `:<act>` up to next top-level unescaped `:` (not inside `(...)` or `{...}`).
        let mut act = Vec::new();
        if raw.get(i) == Some(&b':') {
            i += 1;
            let mut paren = 0usize;
            let mut brace = 0usize;
            while i < raw.len() {
                let b = raw[i];
                if b == b'\\' && i + 1 < raw.len() {
                    if paren == 0 && brace == 0 && raw[i + 1] == b':' {
                        act.push(b':');
                    } else {
                        act.push(b'\\');
                        act.push(raw[i + 1]);
                    }
                    i += 2;
                    continue;
                }
                if b == b':' && paren == 0 && brace == 0 {
                    break;
                }
                match b {
                    b'(' => paren += 1,
                    b')' => paren = paren.saturating_sub(1),
                    b'{' => brace += 1,
                    b'}' => brace = brace.saturating_sub(1),
                    _ => {}
                }
                act.push(b);
                i += 1;
            }
        }

        let action = if act.is_empty() {
            SmallBytes::from(" ")
        } else {
            SmallBytes::from(act)
        };
        args.push(CaArg {
            pos: Some(arg_num),
            optional,
            rest_mode,
            stop_pat,
            message: SmallBytes::from(msg),
            action,
            exclusions: Vec::new(),
            explicit_empty_excl: false,
            group_idx,
        });
        arg_num += 1;
    }

    args
}

fn split_msg_and_action(raw: &[u8]) -> (SmallBytes, SmallBytes) {
    let mut msg = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() {
            msg.push(raw[i + 1]);
            i += 2;
        } else if raw[i] == b':' {
            i += 1;
            let act_raw = &raw[i..];
            let action = if act_raw.is_empty() {
                SmallBytes::from(" ")
            } else {
                SmallBytes::from_slice(act_raw)
            };
            return (SmallBytes::from(msg), action);
        } else {
            msg.push(raw[i]);
            i += 1;
        }
    }
    (SmallBytes::from(msg), SmallBytes::from(" "))
}
