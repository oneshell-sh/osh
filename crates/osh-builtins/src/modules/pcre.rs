//! `zsh/pcre` module builtins (`pcre_compile`, `pcre_study`, `pcre_match`).

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::regex::{CompiledRegex, PcreFlags, PcreSpec};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_utf8_locale, is_valid_ident, parse_int_arg, write_builtin_stderr};

/// `pcre_compile [-aimxs] [--] PCRE`
pub(crate) fn builtin_pcre_compile<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut flags = PcreFlags::empty();
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'a' => flags.insert(PcreFlags::ANCHORED),
            b'i' => flags.insert(PcreFlags::CASELESS),
            b'm' => flags.insert(PcreFlags::MULTILINE),
            b'x' => flags.insert(PcreFlags::EXTENDED),
            b's' => flags.insert(PcreFlags::DOTALL),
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

    let Ok(pat_str) = std::str::from_utf8(pat.as_bytes()) else {
        write_builtin_stderr(
            state,
            world,
            "pcre_compile",
            "invalid UTF-8 in PCRE pattern",
        );
        return Ok(ExitStatus::FAILURE);
    };
    let unicode = is_utf8_locale(state);
    let re = match CompiledRegex::compile_pcre(pat_str, flags, unicode) {
        Ok(re) => re,
        Err(err) => {
            write_builtin_stderr(state, world, "pcre_compile", &err);
            return Ok(ExitStatus::FAILURE);
        }
    };

    state.session.pcre_spec = Some(PcreSpec {
        flags,
        unicode,
        pattern: pat.as_bytes().to_vec(),
        regex: re,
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
    if state.session.pcre_spec.is_none() {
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

    let Some(spec) = state.session.pcre_spec.clone() else {
        write_builtin_stderr(state, world, "pcre_match", "no pattern has been compiled");
        return Ok(ExitStatus::FAILURE);
    };

    let haystack = subject.as_bytes();
    if offset > 0 && offset >= haystack.len() {
        return Ok(ExitStatus::FAILURE);
    }

    let unicode = is_utf8_locale(state);
    let regex = if spec.unicode == unicode {
        spec.regex
    } else {
        let Ok(pat_str) = std::str::from_utf8(&spec.pattern) else {
            write_builtin_stderr(state, world, "pcre_match", "invalid UTF-8 in PCRE pattern");
            return Ok(ExitStatus::FAILURE);
        };
        match state
            .session
            .regex_cache
            .get_or_compile_pcre(pat_str, spec.flags, unicode)
        {
            Ok(re) => re,
            Err(err) => {
                write_builtin_stderr(state, world, "pcre_match", &err);
                return Ok(ExitStatus::FAILURE);
            }
        }
    };

    let anchored = spec.flags.contains(PcreFlags::ANCHORED);
    let spans = match regex.captures_at(haystack, offset, anchored, unicode) {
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
