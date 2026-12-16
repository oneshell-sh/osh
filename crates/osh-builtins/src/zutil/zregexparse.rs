//! `zregexparse` builtin (`zsh/zutil` module): Thompson-NFA regex-based parser
//! supporting Zsh extended glob elements, lookahead, guards, completion actions,
//! and deferred commit actions.

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::{Pattern, PatternOpts, compile_pattern_bytes};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{is_valid_ident, write_stderr};

const ZREGEX_PATTERN_OPTS: PatternOpts = PatternOpts {
    extended_glob: true,
    ksh_glob: false,
    nocase: false,
};

struct CompiledElement {
    pattern: CompiledPat,
    lookahead: Option<CompiledPat>,
    guard: Option<Vec<u8>>,
    cactions: Vec<Vec<u8>>,
    cutoff: bool,
}

enum CompiledPat {
    Empty,
    Never,
    Glob(Pattern),
}

impl CompiledPat {
    fn compile(raw: &[u8]) -> Self {
        if raw.is_empty() {
            return Self::Empty;
        }
        if raw == b"[]" {
            return Self::Never;
        }
        let wrapped = wrap_top_level_alt(raw);
        let pat = compile_pattern_bytes(wrapped.as_slice(), ZREGEX_PATTERN_OPTS);
        Self::Glob(pat)
    }

    fn match_prefix(&self, remaining: &[u8]) -> Option<usize> {
        match self {
            Self::Empty => Some(0),
            Self::Never => None,
            Self::Glob(Pattern::Literal(lit)) => {
                let lb = lit.as_bytes();
                remaining.starts_with(lb).then_some(lb.len())
            }
            Self::Glob(Pattern::SuffixWildcard { prefix }) => {
                let pb = prefix.as_bytes();
                remaining.starts_with(pb).then_some(remaining.len())
            }
            Self::Glob(pat) => (0..=remaining.len())
                .rev()
                .find(|&end| pat.is_match(&remaining[..end])),
        }
    }
}

fn wrap_top_level_alt(raw: &[u8]) -> Vec<u8> {
    let mut depth = 0usize;
    let mut in_class = false;
    let mut escaped = false;
    let mut has_top_pipe = false;

    for &b in raw {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
            continue;
        }
        match b {
            b'[' => in_class = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'|' if depth == 0 => {
                has_top_pipe = true;
                break;
            }
            _ => {}
        }
    }

    if !has_top_pipe {
        return raw.to_vec();
    }
    let mut out = Vec::with_capacity(raw.len() + 2);
    out.push(b'(');
    out.extend_from_slice(raw);
    out.push(b')');
    out
}

#[derive(Clone)]
enum Edge {
    Epsilon(usize),
    Action(Vec<u8>, usize),
    Element(usize, usize),
}

struct Nfa {
    states: Vec<Vec<Edge>>,
    elements: Vec<CompiledElement>,
    start: usize,
    accept: usize,
}

impl Nfa {
    fn new() -> Self {
        Self {
            states: Vec::new(),
            elements: Vec::new(),
            start: 0,
            accept: 0,
        }
    }

    fn new_state(&mut self) -> usize {
        let id = self.states.len();
        self.states.push(Vec::new());
        id
    }

    fn add_edge(&mut self, from: usize, edge: Edge) {
        self.states[from].push(edge);
    }

    fn add_element(&mut self, elem: CompiledElement) -> usize {
        let id = self.elements.len();
        self.elements.push(elem);
        id
    }
}

struct Parser<'a> {
    tokens: &'a [SmallBytes],
    pos: usize,
    nfa: Nfa,
}

impl<'a> Parser<'a> {
    fn new(tokens: &'a [SmallBytes]) -> Self {
        Self {
            tokens,
            pos: 0,
            nfa: Nfa::new(),
        }
    }

    fn peek(&self) -> Option<&'a [u8]> {
        self.tokens.get(self.pos).map(SmallBytes::as_bytes)
    }

    fn parse_all(mut self) -> Result<Nfa, String> {
        let (start, accept) = self.parse_alt()?;
        if self.pos < self.tokens.len() {
            return Err(format!(
                "unexpected token: {}",
                String::from_utf8_lossy(self.tokens[self.pos].as_bytes())
            ));
        }
        self.nfa.start = start;
        self.nfa.accept = accept;
        Ok(self.nfa)
    }

    fn parse_alt(&mut self) -> Result<(usize, usize), String> {
        let first = self.parse_seq()?;
        let mut branches = vec![first];
        while self.peek() == Some(b"|") {
            self.pos += 1;
            branches.push(self.parse_seq()?);
        }
        if branches.len() == 1 {
            return Ok(branches[0]);
        }
        let s = self.nfa.new_state();
        let e = self.nfa.new_state();
        for (bs, be) in branches {
            self.nfa.add_edge(s, Edge::Epsilon(bs));
            self.nfa.add_edge(be, Edge::Epsilon(e));
        }
        Ok((s, e))
    }

    fn parse_seq(&mut self) -> Result<(usize, usize), String> {
        let mut cur: Option<(usize, usize)> = None;
        while let Some(tok) = self.peek() {
            if tok == b")" || tok == b"|" {
                break;
            }
            let frag = self.parse_closure()?;
            cur = match cur {
                None => Some(frag),
                Some((s1, e1)) => {
                    self.nfa.add_edge(e1, Edge::Epsilon(frag.0));
                    Some((s1, frag.1))
                }
            };
        }
        Ok(match cur {
            Some(frag) => frag,
            None => {
                let s = self.nfa.new_state();
                (s, s)
            }
        })
    }

    fn parse_closure(&mut self) -> Result<(usize, usize), String> {
        let mut frag = self.parse_atom()?;
        while let Some(tok) = self.peek() {
            if tok == b"#" || tok == b"##" {
                self.pos += 1;
                let s = self.nfa.new_state();
                let e = self.nfa.new_state();
                // Prefer entering the repeated fragment before exiting.
                self.nfa.add_edge(s, Edge::Epsilon(frag.0));
                self.nfa.add_edge(s, Edge::Epsilon(e));
                self.nfa.add_edge(frag.1, Edge::Epsilon(frag.0));
                self.nfa.add_edge(frag.1, Edge::Epsilon(e));
                frag = (s, e);
            } else {
                break;
            }
        }
        Ok(frag)
    }

    fn parse_atom(&mut self) -> Result<(usize, usize), String> {
        let Some(tok) = self.peek() else {
            return Err("unexpected end of regex".to_owned());
        };
        if tok == b"(" {
            self.pos += 1;
            let inner = self.parse_alt()?;
            if self.peek() != Some(b")") {
                return Err("missing closing ')'".to_owned());
            }
            self.pos += 1;
            return Ok(inner);
        }
        if let Some(rest) = tok.strip_prefix(b"{") {
            self.pos += 1;
            let body = rest.strip_suffix(b"}").unwrap_or(rest);
            let s = self.nfa.new_state();
            let e = self.nfa.new_state();
            self.nfa.add_edge(s, Edge::Action(body.to_vec(), e));
            return Ok((s, e));
        }
        if tok.starts_with(b"/") {
            let elem = self.parse_element()?;
            let elem_id = self.nfa.add_element(elem);
            let s = self.nfa.new_state();
            let e = self.nfa.new_state();
            self.nfa.add_edge(s, Edge::Element(elem_id, e));
            return Ok((s, e));
        }
        Err(format!(
            "invalid regex element: {}",
            String::from_utf8_lossy(tok)
        ))
    }

    fn parse_element(&mut self) -> Result<CompiledElement, String> {
        let tok = self.tokens[self.pos].as_bytes();
        self.pos += 1;

        let (pat_bytes, suffix) = split_delimited_pattern(tok, b'/')
            .ok_or_else(|| format!("unterminated pattern: {}", String::from_utf8_lossy(tok)))?;

        let cutoff = match suffix {
            b"+" => false,
            b"-" => true,
            b"" => !pat_bytes.is_empty(),
            _ => {
                return Err(format!(
                    "invalid pattern modifier: {}",
                    String::from_utf8_lossy(suffix)
                ));
            }
        };

        let mut lookahead: Option<CompiledPat> = None;
        if let Some(next) = self.peek()
            && next.starts_with(b"%")
        {
            self.pos += 1;
            let (la_bytes, _) = split_delimited_pattern(next, b'%').ok_or_else(|| {
                format!("unterminated lookahead: {}", String::from_utf8_lossy(next))
            })?;
            lookahead = Some(CompiledPat::compile(&la_bytes));
        }

        let mut guard: Option<Vec<u8>> = None;
        if let Some(next) = self.peek()
            && let Some(g) = next.strip_prefix(b"-")
        {
            self.pos += 1;
            guard = Some(g.to_vec());
        }

        let mut cactions = Vec::new();
        while let Some(next) = self.peek() {
            if let Some(ca) = next.strip_prefix(b":") {
                self.pos += 1;
                cactions.push(ca.to_vec());
            } else {
                break;
            }
        }

        Ok(CompiledElement {
            pattern: CompiledPat::compile(&pat_bytes),
            lookahead,
            guard,
            cactions,
            cutoff,
        })
    }
}

fn split_delimited_pattern(tok: &[u8], delim: u8) -> Option<(Vec<u8>, &[u8])> {
    if tok.first() != Some(&delim) {
        return None;
    }
    let mut pat = Vec::with_capacity(tok.len());
    let mut i = 1usize;
    while i < tok.len() {
        if tok[i] == b'\\' && i + 1 < tok.len() && tok[i + 1] == delim {
            pat.push(delim);
            i += 2;
            continue;
        }
        if tok[i] == delim {
            return Some((pat, &tok[i + 1..]));
        }
        pat.push(tok[i]);
        i += 1;
    }
    None
}

struct Outgoing {
    elem_id: usize,
    target: usize,
    pre_actions: Vec<Vec<u8>>,
}

struct StateInfo {
    outgoing: Vec<Outgoing>,
    accept_actions: Option<Vec<Vec<u8>>>,
}

fn inspect_state(nfa: &Nfa, start: usize) -> StateInfo {
    let mut visited = vec![false; nfa.states.len()];
    let mut seen_out: Vec<(usize, usize)> = Vec::new();
    let mut outgoing = Vec::new();
    let mut accept_actions: Option<Vec<Vec<u8>>> = None;
    let mut action_stack: Vec<Vec<u8>> = Vec::new();

    dfs_state(
        nfa,
        start,
        &mut visited,
        &mut action_stack,
        &mut seen_out,
        &mut outgoing,
        &mut accept_actions,
    );

    StateInfo {
        outgoing,
        accept_actions,
    }
}

fn dfs_state(
    nfa: &Nfa,
    state: usize,
    visited: &mut [bool],
    action_stack: &mut Vec<Vec<u8>>,
    seen_out: &mut Vec<(usize, usize)>,
    outgoing: &mut Vec<Outgoing>,
    accept_actions: &mut Option<Vec<Vec<u8>>>,
) {
    if visited[state] {
        return;
    }
    visited[state] = true;

    if state == nfa.accept && accept_actions.is_none() {
        *accept_actions = Some(action_stack.clone());
    }

    for edge in &nfa.states[state] {
        match edge {
            Edge::Epsilon(next) => {
                dfs_state(
                    nfa,
                    *next,
                    visited,
                    action_stack,
                    seen_out,
                    outgoing,
                    accept_actions,
                );
            }
            Edge::Action(code, next) => {
                action_stack.push(code.clone());
                dfs_state(
                    nfa,
                    *next,
                    visited,
                    action_stack,
                    seen_out,
                    outgoing,
                    accept_actions,
                );
                action_stack.pop();
            }
            Edge::Element(elem_id, target) => {
                let key = (*elem_id, *target);
                if !seen_out.contains(&key) {
                    seen_out.push(key);
                    outgoing.push(Outgoing {
                        elem_id: *elem_id,
                        target: *target,
                        pre_actions: action_stack.clone(),
                    });
                }
            }
        }
    }
}

/// `zregexparse [-c] var1 var2 string regex-spec...`
pub(crate) fn builtin_zregexparse<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.modules.load("zsh/zutil");

    let mut idx = 0usize;
    let mut comp_mode = false;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b == b"-c" {
            comp_mode = true;
            idx += 1;
        } else if b.starts_with(b"-") && b.len() > 1 {
            write_stderr(
                world,
                "zregexparse",
                &format!("bad option: {}", String::from_utf8_lossy(b)),
            );
            return Ok(ExitStatus(3));
        } else {
            break;
        }
    }

    let rest = &args[idx..];
    if rest.len() < 3 {
        write_stderr(world, "zregexparse", "not enough arguments");
        return Ok(ExitStatus(3));
    }

    let var1 = rest[0].as_bytes();
    let var2 = rest[1].as_bytes();
    if !is_valid_ident(var1) || !is_valid_ident(var2) {
        write_stderr(world, "zregexparse", "invalid parameter name");
        return Ok(ExitStatus(3));
    }

    let input = rest[2].as_bytes();
    let nfa = match Parser::new(&rest[3..]).parse_all() {
        Ok(nfa) => nfa,
        Err(msg) => {
            write_stderr(world, "zregexparse", &msg);
            return Ok(ExitStatus(3));
        }
    };

    let spec = RunSpec {
        var1,
        var2,
        input,
        comp_mode,
    };
    run_nfa(&nfa, &spec, state, world, host)
}

struct RunSpec<'a> {
    var1: &'a [u8],
    var2: &'a [u8],
    input: &'a [u8],
    comp_mode: bool,
}

struct MatchedStep {
    elem_id: usize,
    target: usize,
    mlen: usize,
    pre_actions: Vec<Vec<u8>>,
    matched_bytes: Vec<u8>,
}

fn run_nfa<W: OsWorld>(
    nfa: &Nfa,
    spec: &RunSpec<'_>,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut cur_state = nfa.start;
    let mut pos = 0usize;
    let mut p1 = 0usize;
    let mut p2 = 0usize;
    let mut last_match: Option<Vec<u8>> = None;
    let mut pending_cactions: Vec<Vec<u8>> = Vec::new();
    let mut zero_len_visited: Vec<(usize, usize)> = Vec::new();

    loop {
        let info = inspect_state(nfa, cur_state);

        if pos == spec.input.len()
            && let Some(ref accept_actions) = info.accept_actions
        {
            set_pos_vars(state, spec.var1, spec.var2, p1, p2)?;
            if let Some(ref matched) = last_match {
                set_match_vars(state, matched)?;
            }
            for action in accept_actions {
                eval_action(state, world, host, action)?;
            }
            return Ok(if spec.comp_mode {
                ExitStatus(2)
            } else {
                ExitStatus::SUCCESS
            });
        }

        if info.outgoing.is_empty() {
            set_pos_vars(state, spec.var1, spec.var2, p1, p2)?;
            return Ok(ExitStatus(2));
        }

        let remaining = &spec.input[pos..];
        let mut matched_step: Option<MatchedStep> = None;

        for out in &info.outgoing {
            let elem = &nfa.elements[out.elem_id];
            let Some(mlen) = elem.pattern.match_prefix(remaining) else {
                continue;
            };
            if mlen == 0 && zero_len_visited.contains(&(out.elem_id, pos)) {
                continue;
            }
            if let Some(ref la) = elem.lookahead
                && la.match_prefix(&remaining[mlen..]).is_none()
            {
                continue;
            }
            let matched_bytes = remaining[..mlen].to_vec();
            if let Some(ref guard) = elem.guard {
                set_pos_vars(state, spec.var1, spec.var2, p1, p2)?;
                set_match_vars(state, &matched_bytes)?;
                let g_status = eval_action(state, world, host, guard)?;
                if !g_status.is_success() {
                    continue;
                }
            }
            matched_step = Some(MatchedStep {
                elem_id: out.elem_id,
                target: out.target,
                mlen,
                pre_actions: out.pre_actions.clone(),
                matched_bytes,
            });
            break;
        }

        let Some(step) = matched_step else {
            set_pos_vars(state, spec.var1, spec.var2, p1, p2)?;
            for ca in &pending_cactions {
                eval_action(state, world, host, ca)?;
            }
            for out in &info.outgoing {
                for ca in &nfa.elements[out.elem_id].cactions {
                    eval_action(state, world, host, ca)?;
                }
            }
            return Ok(ExitStatus::FAILURE);
        };

        // Run deferred actions from the previous transition before advancing position.
        if !step.pre_actions.is_empty() {
            set_pos_vars(state, spec.var1, spec.var2, p1, p2)?;
            if let Some(ref prev_m) = last_match {
                set_match_vars(state, prev_m)?;
            }
            for action in &step.pre_actions {
                eval_action(state, world, host, action)?;
            }
        }

        if step.mlen == 0 {
            zero_len_visited.push((step.elem_id, pos));
        } else {
            zero_len_visited.clear();
        }

        let elem = &nfa.elements[step.elem_id];
        pos += step.mlen;
        p2 = pos;
        if elem.cutoff {
            p1 = pos;
            pending_cactions.clear();
        } else {
            for ca in &elem.cactions {
                pending_cactions.push(ca.clone());
            }
        }
        last_match = Some(step.matched_bytes);
        cur_state = step.target;
    }
}

fn eval_action<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    code: &[u8],
) -> Result<ExitStatus, VmError> {
    if code.is_empty() {
        return Ok(ExitStatus::SUCCESS);
    }
    let dialect = state.policy.dialect;
    host.eval_bytes(state, world, dialect, code)
}

fn set_pos_vars(
    state: &mut ShellState,
    var1: &[u8],
    var2: &[u8],
    p1: usize,
    p2: usize,
) -> Result<(), VmError> {
    let policy = state.policy.clone();
    let s1 = state.intern(var1);
    let s2 = state.intern(var2);
    state.scopes.set_var(
        s1,
        Value::Scalar(SmallBytes::from(p1.to_string())),
        AssignScope::Default,
        &policy,
    )?;
    state.scopes.set_var(
        s2,
        Value::Scalar(SmallBytes::from(p2.to_string())),
        AssignScope::Default,
        &policy,
    )?;
    Ok(())
}

fn set_match_vars(state: &mut ShellState, matched: &[u8]) -> Result<(), VmError> {
    let policy = state.policy.clone();
    let char_len = std::str::from_utf8(matched).map_or(matched.len(), |s| s.chars().count());
    let match_sym = state.intern_str("match");
    let mbegin_sym = state.intern_str("mbegin");
    let mend_sym = state.intern_str("mend");
    state.scopes.set_var(
        match_sym,
        Value::DenseArray(vec![SmallBytes::from_slice(matched)]),
        AssignScope::Default,
        &policy,
    )?;
    state.scopes.set_var(
        mbegin_sym,
        Value::DenseArray(vec![SmallBytes::from("1")]),
        AssignScope::Default,
        &policy,
    )?;
    state.scopes.set_var(
        mend_sym,
        Value::DenseArray(vec![SmallBytes::from(char_len.to_string())]),
        AssignScope::Default,
        &policy,
    )?;
    Ok(())
}
