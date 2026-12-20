//! `zsh/pcre` module builtins (`pcre_compile`, `pcre_study`, `pcre_match`).

use std::cell::RefCell;
use std::sync::Arc;

use fancy_regex::{BytesMode, Regex, RegexBuilder, RegexInput};
use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_utf8_locale, is_valid_ident, parse_int_arg, write_builtin_stderr};

const PCRE_SPEC_VAR: &str = "__osh_pcre_spec";

const FLAG_ANCHORED: u8 = 1 << 0;
const FLAG_CASELESS: u8 = 1 << 1;
const FLAG_MULTILINE: u8 = 1 << 2;
const FLAG_EXTENDED: u8 = 1 << 3;
const FLAG_DOTALL: u8 = 1 << 4;

struct CachedPcre {
    compile_flags: u8,
    unicode: bool,
    pattern: Vec<u8>,
    regex: Arc<Regex>,
}

struct PcreCaptureSpans {
    whole: (usize, usize),
    groups: Vec<Option<(usize, usize)>>,
}

thread_local! {
    static PCRE_CACHE: RefCell<Option<CachedPcre>> = const { RefCell::new(None) };
}

/// `pcre_compile [-aimxs] [--] PCRE`
pub(crate) fn builtin_pcre_compile<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut flags = 0u8;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'a' => flags |= FLAG_ANCHORED,
            b'i' => flags |= FLAG_CASELESS,
            b'm' => flags |= FLAG_MULTILINE,
            b'x' => flags |= FLAG_EXTENDED,
            b's' => flags |= FLAG_DOTALL,
            _ => return Ok(fp.bad_option(state, world, "pcre_compile", c)),
        }
    }
    let rest = fp.rest();
    let [pat] = rest else {
        let msg = if rest.is_empty() {
            "not enough arguments"
        } else {
            "too many arguments"
        };
        write_builtin_stderr(state, world, "pcre_compile", msg);
        return Ok(ExitStatus::FAILURE);
    };

    let unicode = is_utf8_locale(state);
    let re = match compile_pcre_regex(flags, pat.as_bytes(), unicode) {
        Ok(re) => re,
        Err(err) => {
            write_builtin_stderr(state, world, "pcre_compile", &err);
            return Ok(ExitStatus::FAILURE);
        }
    };

    store_pcre_spec(state, flags, pat.as_bytes())?;
    PCRE_CACHE.with(|cell| {
        *cell.borrow_mut() = Some(CachedPcre {
            compile_flags: flags & !FLAG_ANCHORED,
            unicode,
            pattern: pat.as_bytes().to_vec(),
            regex: Arc::new(re),
        });
    });
    Ok(ExitStatus::SUCCESS)
}

/// `pcre_study`
pub(crate) fn builtin_pcre_study<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !args.is_empty() {
        write_builtin_stderr(state, world, "pcre_study", "too many arguments");
        return Ok(ExitStatus::FAILURE);
    }
    if load_pcre_spec(state).is_none() {
        write_builtin_stderr(
            state,
            world,
            "pcre_study",
            "no pattern has been compiled for study",
        );
        return Ok(ExitStatus::FAILURE);
    }
    Ok(ExitStatus::SUCCESS)
}

/// `pcre_match [-v var] [-a arr] [-n offset] [-b] [--] string`
pub(crate) fn builtin_pcre_match<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut match_var: SmallBytes = SmallBytes::from("MATCH");
    let mut submatch_arr: SmallBytes = SmallBytes::from("match");
    let mut offset: usize = 0;
    let mut want_offsets = false;

    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'v' => match fp.take_arg_or_err(state, world, "pcre_match", b'v') {
                Ok(v) => match_var = SmallBytes::from_slice(v),
                Err(st) => return Ok(st),
            },
            b'a' => match fp.take_arg_or_err(state, world, "pcre_match", b'a') {
                Ok(v) => submatch_arr = SmallBytes::from_slice(v),
                Err(st) => return Ok(st),
            },
            b'n' => match fp.take_arg_or_err(state, world, "pcre_match", b'n') {
                Ok(v) => match parse_int_arg(v) {
                    Some(n) if n >= 0 => offset = n as usize,
                    _ => {
                        write_builtin_stderr(state, world, "pcre_match", "invalid offset");
                        return Ok(ExitStatus::FAILURE);
                    }
                },
                Err(st) => return Ok(st),
            },
            b'b' => want_offsets = true,
            _ => return Ok(fp.bad_option(state, world, "pcre_match", c)),
        }
    }

    let rest = fp.rest();
    let [subject] = rest else {
        let msg = if rest.is_empty() {
            "not enough arguments"
        } else {
            "too many arguments"
        };
        write_builtin_stderr(state, world, "pcre_match", msg);
        return Ok(ExitStatus::FAILURE);
    };

    if !is_valid_ident(match_var.as_bytes()) || !is_valid_ident(submatch_arr.as_bytes()) {
        write_builtin_stderr(state, world, "pcre_match", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }

    let Some((flags, pattern)) = load_pcre_spec(state) else {
        write_builtin_stderr(state, world, "pcre_match", "no pattern has been compiled");
        return Ok(ExitStatus::FAILURE);
    };

    let haystack = subject.as_bytes();
    if offset > 0 && offset >= haystack.len() {
        return Ok(ExitStatus::FAILURE);
    }

    let unicode = is_utf8_locale(state);
    let regex = match get_or_compile_pcre(flags, &pattern, unicode) {
        Ok(re) => re,
        Err(err) => {
            write_builtin_stderr(state, world, "pcre_match", &err);
            return Ok(ExitStatus::FAILURE);
        }
    };

    let anchored = (flags & FLAG_ANCHORED) != 0;
    let spans = match match_pcre_spans(&regex, haystack, offset, anchored, unicode) {
        Ok(Some(spans)) => spans,
        Ok(None) => return Ok(ExitStatus::FAILURE),
        Err(err) => {
            write_builtin_stderr(state, world, "pcre_match", &err);
            return Ok(ExitStatus::FAILURE);
        }
    };

    let whole_bytes = SmallBytes::from_slice(
        haystack
            .get(spans.whole.0..spans.whole.1)
            .unwrap_or_default(),
    );
    let last_group = spans
        .groups
        .iter()
        .rposition(Option::is_some)
        .map_or(0, |idx| idx + 1);
    let mut submatches = Vec::with_capacity(last_group);
    for group in &spans.groups[..last_group] {
        let val = group.map_or_else(SmallBytes::empty, |(s, e)| {
            SmallBytes::from_slice(haystack.get(s..e).unwrap_or_default())
        });
        submatches.push(val);
    }

    let policy = state.core.options;
    let var_sym = state.intern(match_var.as_bytes());
    let arr_sym = state.intern(submatch_arr.as_bytes());
    state.core.scopes.set_var(
        var_sym,
        Value::Scalar(whole_bytes),
        AssignScope::Default,
        &policy,
    )?;
    state.core.scopes.set_var(
        arr_sym,
        Value::DenseArray(submatches),
        AssignScope::Default,
        &policy,
    )?;

    if want_offsets {
        let (start, end) = spans.whole;
        let op_sym = state.intern_str("ZPCRE_OP");
        state.core.scopes.set_var(
            op_sym,
            Value::Scalar(SmallBytes::from(format!("{start} {end}"))),
            AssignScope::Default,
            &policy,
        )?;
    }

    Ok(ExitStatus::SUCCESS)
}

fn match_pcre_spans(
    regex: &Regex,
    haystack: &[u8],
    offset: usize,
    anchored: bool,
    unicode: bool,
) -> Result<Option<PcreCaptureSpans>, String> {
    if unicode {
        let subject_str =
            std::str::from_utf8(haystack).map_err(|_| "invalid UTF-8 in subject".to_owned())?;
        if !subject_str.is_char_boundary(offset) {
            return Err("invalid UTF-8 offset".to_owned());
        }
        let input = RegexInput::new(subject_str)
            .from_pos(offset)
            .anchored(anchored);
        let caps = regex
            .captures_input(input)
            .map_err(|e| format!("error in pcre_match: {e}"))?;
        Ok(caps.and_then(|c| {
            let whole = c.get(0)?;
            let groups = (1..c.len())
                .map(|idx| c.get(idx).map(|m| (m.start(), m.end())))
                .collect();
            Some(PcreCaptureSpans {
                whole: (whole.start(), whole.end()),
                groups,
            })
        }))
    } else {
        let input = RegexInput::new(haystack)
            .from_pos(offset)
            .anchored(anchored);
        let caps = regex
            .captures_input(input)
            .map_err(|e| format!("error in pcre_match: {e}"))?;
        Ok(caps.and_then(|c| {
            let whole = c.get(0)?;
            let groups = (1..c.len())
                .map(|idx| c.get(idx).map(|m| (m.start(), m.end())))
                .collect();
            Some(PcreCaptureSpans {
                whole: (whole.start(), whole.end()),
                groups,
            })
        }))
    }
}

fn get_or_compile_pcre(flags: u8, pattern: &[u8], unicode: bool) -> Result<Arc<Regex>, String> {
    let compile_flags = flags & !FLAG_ANCHORED;
    if let Some(cached) = PCRE_CACHE.with(|cell| {
        cell.borrow().as_ref().and_then(|c| {
            (c.compile_flags == compile_flags
                && c.unicode == unicode
                && c.pattern.as_slice() == pattern)
                .then(|| Arc::clone(&c.regex))
        })
    }) {
        return Ok(cached);
    }
    let re = Arc::new(compile_pcre_regex(flags, pattern, unicode)?);
    PCRE_CACHE.with(|cell| {
        *cell.borrow_mut() = Some(CachedPcre {
            compile_flags,
            unicode,
            pattern: pattern.to_vec(),
            regex: Arc::clone(&re),
        });
    });
    Ok(re)
}

fn compile_pcre_regex(flags: u8, pattern: &[u8], unicode: bool) -> Result<Regex, String> {
    let raw_str =
        std::str::from_utf8(pattern).map_err(|_| "invalid UTF-8 in PCRE pattern".to_owned())?;
    let translated = translate_pcre_escapes(raw_str);
    let bytes_mode = if unicode {
        BytesMode::Unicode
    } else {
        BytesMode::Ascii
    };
    RegexBuilder::new(&translated)
        .bytes_mode(bytes_mode)
        .case_insensitive((flags & FLAG_CASELESS) != 0)
        .multi_line((flags & FLAG_MULTILINE) != 0)
        .ignore_whitespace((flags & FLAG_EXTENDED) != 0)
        .dot_matches_new_line((flags & FLAG_DOTALL) != 0)
        .build()
        .map_err(|e| format!("failed to compile PCRE: {e}"))
}

fn translate_pcre_escapes(pat: &str) -> std::borrow::Cow<'_, str> {
    if !pat.contains("\\0") {
        return std::borrow::Cow::Borrowed(pat);
    }
    let bytes = pat.as_bytes();
    let mut out = String::with_capacity(pat.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push_str("\\\\");
                    i += 2;
                    continue;
                }
                b'0' => {
                    out.push_str("\\x00");
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let Some(ch) = pat[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    std::borrow::Cow::Owned(out)
}

fn store_pcre_spec(state: &mut ShellState, flags: u8, pattern: &[u8]) -> Result<(), VmError> {
    let sym = state.intern_str(PCRE_SPEC_VAR);
    let mut encoded = Vec::with_capacity(1 + pattern.len());
    encoded.push(flags);
    encoded.extend_from_slice(pattern);
    let policy = state.core.options;
    state.core.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(encoded)),
        AssignScope::Global,
        &policy,
    )?;
    if let Some(fi) = state.core.scopes.frames.first_mut()
        && let Some(si) = fi.find_slot(sym)
        && let ScopeCell::Slot(ref mut slot) = fi.slots[si]
    {
        slot.flags |= VarFlags::HIDE;
    }
    Ok(())
}

fn load_pcre_spec(state: &ShellState) -> Option<(u8, Vec<u8>)> {
    let sym = state.core.interner.lookup(PCRE_SPEC_VAR.as_bytes())?;
    let frame = state.core.scopes.frames.first()?;
    let si = frame.find_slot(sym)?;
    let ScopeCell::Slot(slot) = &frame.slots[si] else {
        return None;
    };
    let Some(Value::Scalar(ref raw)) = slot.value else {
        return None;
    };
    let (&flags, pat) = raw.as_bytes().split_first()?;
    Some((flags, pat.to_vec()))
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, SmallBytes};
    use osh_hir::AssignScope;
    use osh_state::{ShellState, Value};
    use osh_sys::MockWorld;
    use osh_vm::NoopEvalHost;

    use super::{builtin_pcre_compile, builtin_pcre_match};

    fn make_state(locale: &str) -> ShellState {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let policy = state.core.options;
        let sym = state.intern_str("LC_ALL");
        state
            .core
            .scopes
            .set_var(
                sym,
                Value::Scalar(SmallBytes::from(locale)),
                AssignScope::Global,
                &policy,
            )
            .expect("set LC_ALL");
        state
    }

    fn sb(args: &[&str]) -> Vec<SmallBytes> {
        args.iter().map(|&s| SmallBytes::from(s)).collect()
    }

    fn get_scalar(state: &mut ShellState, name: &str) -> Option<Vec<u8>> {
        let sym = state.intern_str(name);
        match state
            .core
            .scopes
            .get(sym)
            .and_then(|slot| slot.value.as_ref())
        {
            Some(Value::Scalar(s)) => Some(s.as_bytes().to_vec()),
            _ => None,
        }
    }

    fn get_array(state: &mut ShellState, name: &str) -> Option<Vec<Vec<u8>>> {
        let sym = state.intern_str(name);
        match state
            .core
            .scopes
            .get(sym)
            .and_then(|slot| slot.value.as_ref())
        {
            Some(Value::DenseArray(arr)) => {
                Some(arr.iter().map(|s| s.as_bytes().to_vec()).collect())
            }
            _ => None,
        }
    }

    fn compile_and_match(
        state: &mut ShellState,
        compile_args: &[&str],
        match_args: &[&str],
    ) -> ExitStatus {
        let mut world = MockWorld::new();
        let mut host = NoopEvalHost;
        let rc = builtin_pcre_compile(&sb(compile_args), state, &mut world, &mut host)
            .expect("pcre_compile");
        assert_eq!(
            rc,
            ExitStatus::SUCCESS,
            "pcre_compile {:?} failed: {}",
            compile_args,
            String::from_utf8_lossy(world.stderr_bytes())
        );
        builtin_pcre_match(&sb(match_args), state, &mut world, &mut host).expect("pcre_match")
    }

    fn assert_matches(
        state: &mut ShellState,
        compile_args: &[&str],
        match_args: &[&str],
        expected_match: &[u8],
        expected_op: &[u8],
    ) {
        assert_eq!(
            compile_and_match(state, compile_args, match_args),
            ExitStatus::SUCCESS,
            "expected match for compile={compile_args:?} match={match_args:?}"
        );
        assert_eq!(get_scalar(state, "MATCH").as_deref(), Some(expected_match));
        assert_eq!(get_scalar(state, "ZPCRE_OP").as_deref(), Some(expected_op));
    }

    fn assert_no_match(state: &mut ShellState, compile_args: &[&str], match_args: &[&str]) {
        assert_eq!(
            compile_and_match(state, compile_args, match_args),
            ExitStatus::FAILURE,
            "expected no match for compile={compile_args:?} match={match_args:?}"
        );
    }

    #[test]
    fn anchored_offset_preserves_full_subject_anchors() {
        let mut state = make_state("en_US.UTF-8");
        assert_no_match(&mut state, &["-a", "^b"], &["-b", "-n", "1", "ab"]);
        assert_matches(
            &mut state,
            &["-a", "^b"],
            &["-b", "-n", "0", "ba"],
            b"b",
            b"0 1",
        );
        assert_matches(
            &mut state,
            &["-a", "b"],
            &["-b", "-n", "1", "ab"],
            b"b",
            b"1 2",
        );
        assert_no_match(&mut state, &["-a", "c"], &["-b", "-n", "1", "abc"]);
    }

    #[test]
    fn word_boundary_inspects_char_before_offset() {
        let mut state = make_state("en_US.UTF-8");
        assert_no_match(&mut state, &[r"\bb"], &["-b", "-n", "1", "ab"]);
        assert_matches(
            &mut state,
            &[r"\bb"],
            &["-b", "-n", "1", " b"],
            b"b",
            b"1 2",
        );
    }

    #[test]
    fn pcre_lookaround_and_backreferences() {
        let mut state = make_state("en_US.UTF-8");
        assert_matches(&mut state, &[r"(a)\1"], &["-b", "aa"], b"aa", b"0 2");
        assert_eq!(get_array(&mut state, "match"), Some(vec![b"a".to_vec()]));

        assert_matches(
            &mut state,
            &["foo(?=bar)"],
            &["-b", "foobar"],
            b"foo",
            b"0 3",
        );
        assert_matches(
            &mut state,
            &["foo(?!bar)"],
            &["-b", "foobaz"],
            b"foo",
            b"0 3",
        );
        assert_matches(
            &mut state,
            &["(?<=foo)bar"],
            &["-b", "foobar"],
            b"bar",
            b"3 6",
        );
        assert_matches(
            &mut state,
            &["-a", "(?<=foo)bar"],
            &["-b", "-n", "3", "foobar"],
            b"bar",
            b"3 6",
        );
        assert_no_match(
            &mut state,
            &["-a", "(?<!foo)bar"],
            &["-b", "-n", "3", "foobar"],
        );

        // Anchored fancy-VM pattern must not scan forward past offset.
        assert_no_match(&mut state, &["-a", r"(a)\1"], &["-b", "-n", "0", "xaa"]);
        assert_matches(
            &mut state,
            &["-a", r"(a)\1"],
            &["-b", "-n", "1", "xaa"],
            b"aa",
            b"1 3",
        );
    }

    #[test]
    fn anchored_disjunction_and_multiline_anchors() {
        let mut state = make_state("en_US.UTF-8");
        assert_matches(&mut state, &["-a", "a|cb"], &["-b", "cb"], b"cb", b"0 2");
        assert_matches(
            &mut state,
            &["-a", "a|b"],
            &["-b", "-n", "1", "cba"],
            b"b",
            b"1 2",
        );
        assert_no_match(&mut state, &["-a", "a|b"], &["-b", "xab"]);
        assert_matches(
            &mut state,
            &["-a", "^a|b"],
            &["-b", "-n", "1", "ab"],
            b"b",
            b"1 2",
        );
        assert_matches(
            &mut state,
            &["-a", "-m", "^b"],
            &["-b", "-n", "2", "a\nb"],
            b"b",
            b"2 3",
        );
        assert_no_match(
            &mut state,
            &["-a", "-m", r"\Ab"],
            &["-b", "-n", "2", "a\nb"],
        );
    }

    #[test]
    fn offset_bounds_c_locale_raw_bytes_and_bad_utf8_offset() {
        let mut utf8_state = make_state("en_US.UTF-8");
        assert_no_match(&mut utf8_state, &["$"], &["-b", "-n", "2", "ab"]);
        assert_matches(
            &mut utf8_state,
            &["-a", "$"],
            &["-b", "-n", "0", ""],
            b"",
            b"0 0",
        );
        assert_no_match(&mut utf8_state, &["."], &["-n", "1", "→a"]);

        // Raw non-UTF-8 subject bytes in C locale match cleanly.
        let mut c_state = make_state("C");
        let mut world = MockWorld::new();
        let mut host = NoopEvalHost;
        assert_eq!(
            builtin_pcre_compile(&sb(&["."]), &mut c_state, &mut world, &mut host)
                .expect("pcre_compile"),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            builtin_pcre_match(
                &[SmallBytes::from("-b"), SmallBytes::from_slice(b"\xff")],
                &mut c_state,
                &mut world,
                &mut host,
            )
            .expect("pcre_match"),
            ExitStatus::SUCCESS
        );
        assert_eq!(
            get_scalar(&mut c_state, "MATCH").as_deref(),
            Some(b"\xff".as_slice())
        );
        assert_eq!(
            get_scalar(&mut c_state, "ZPCRE_OP").as_deref(),
            Some(b"0 1".as_slice())
        );
    }
}
