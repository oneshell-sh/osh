#![forbid(unsafe_code)]

//! Generative property tests covering historical `fix(...)` commits in `osh`:
//! quoting/ANSI-C escapes, loops/assoc/brackets, comments/`$0`, parser/arrays/aliases,
//! parameter expansions/slices/modifiers, disabled KSH_GLOB extglobs, `typeset -i/-F`,
//! bytecode codec fuzzing (`rkyv`), and MIR `LocalSlot` type verification.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span, SyntaxOptions};
use osh_hir::{ArithBinOp, ArithExpr, HirUnit, Stmt};
use osh_mir::{LocalSlotMeta, MirBuilder, MirTy, MirVerifyError, verify_mir};
use osh_sys::FileMeta;
use osh_vm::{
    CachedChunkRef, FileStamp, compile_hir, decode_bytecode_bundle, encode_bytecode_bundle,
    fast_hash64,
};
use proptest::prelude::*;

const ZSH_BIN: &str = "/usr/bin/zsh";
const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn prop_cfg(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn run_shell_args_env(bin: &str, args: &[&str], envs: &[(&str, &str)]) -> (Vec<u8>, Vec<u8>, i32) {
    let mut cmd = Command::new(bin);
    cmd.args(args).stdin(Stdio::null());
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("failed to execute {bin} {args:?}: {e}"));
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

fn run_shell_args(bin: &str, args: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    run_shell_args_env(bin, args, &[])
}

fn build_batch_script(snippets: &[String]) -> String {
    let mut script = String::new();
    for (idx, body) in snippets.iter().enumerate() {
        script.push_str(&format!("print -r -- '@@CASE:{idx}@@'\n() {{\n"));
        script.push_str(body);
        if !body.ends_with('\n') {
            script.push('\n');
        }
        script.push_str("}\nprint -r -- \"@@RC:$?@@\"\n");
    }
    script
}

fn assert_zsh_batch_parity_env(
    tag: &str,
    snippets: &[String],
    envs: &[(&str, &str)],
) -> Result<(), TestCaseError> {
    let script = build_batch_script(snippets);
    let (z_out, z_err, z_rc) = run_shell_args_env(ZSH_BIN, &["-fc", &script], envs);
    let (o_out, o_err, o_rc) = run_shell_args_env(OSH_BIN, &["-fc", &script], envs);
    prop_assert_eq!(
        (o_rc, o_out.as_slice()),
        (z_rc, z_out.as_slice()),
        "[{}] zsh vs osh mismatch\n--- script ---\n{}\n--- zsh (rc={}) ---\nout={:?}\nerr={:?}\n--- osh (rc={}) ---\nout={:?}\nerr={:?}",
        tag,
        script,
        z_rc,
        String::from_utf8_lossy(&z_out),
        String::from_utf8_lossy(&z_err),
        o_rc,
        String::from_utf8_lossy(&o_out),
        String::from_utf8_lossy(&o_err),
    );
    Ok(())
}

fn assert_zsh_batch_parity(tag: &str, snippets: &[String]) -> Result<(), TestCaseError> {
    assert_zsh_batch_parity_env(tag, snippets, &[])
}

fn assert_zsh_single_parity(tag: &str, args: &[&str]) -> Result<(), TestCaseError> {
    let (z_out, z_err, z_rc) = run_shell_args(ZSH_BIN, args);
    let (o_out, o_err, o_rc) = run_shell_args(OSH_BIN, args);
    prop_assert_eq!(
        (o_rc, o_out.as_slice()),
        (z_rc, z_out.as_slice()),
        "[{}] args={:?}\n  zsh rc={} out={:?} err={:?}\n  osh rc={} out={:?} err={:?}",
        tag,
        args,
        z_rc,
        String::from_utf8_lossy(&z_out),
        String::from_utf8_lossy(&z_err),
        o_rc,
        String::from_utf8_lossy(&o_out),
        String::from_utf8_lossy(&o_err),
    );
    Ok(())
}

/// Quotes a raw string safely for Zsh single-quoted literal embedding.
fn sq(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("osh-prop-{tag}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn safe_token() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_-]{1,8}".prop_map(|s| s)
}

fn safe_text() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::sample::select(vec![
            'a', 'b', 'c', '1', '2', '_', '-', '/', ':', ' ', '.', 'é', '中',
        ]),
        0..=14,
    )
    .prop_map(|cs| cs.into_iter().collect())
}

// ---------------------------------------------------------------------------
// 1. Commit 65e0807: ANSI-C $'...' octal and hex escapes
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum AnsiPiece {
    Octal { digits: u8, val: u8, follow: char },
    Hex { upper: bool, val: u8, follow: char },
    Plain(char),
}

fn ansi_piece_strat() -> impl Strategy<Value = AnsiPiece> {
    prop_oneof![
        (
            1u8..=3,
            1u8..=0o176,
            prop_oneof![Just('z'), Just('8'), Just('9'), Just(' ')]
        )
            .prop_map(|(digits, val, follow)| AnsiPiece::Octal {
                digits,
                val,
                follow
            }),
        (
            any::<bool>(),
            1u8..=0x7e,
            prop_oneof![Just('g'), Just('z'), Just('!')]
        )
            .prop_map(|(upper, val, follow)| AnsiPiece::Hex { upper, val, follow }),
        prop_oneof![Just('a'), Just('Z'), Just('0'), Just('_'), Just('-')]
            .prop_map(AnsiPiece::Plain),
    ]
}

fn render_ansi_c(pieces: &[AnsiPiece]) -> String {
    let mut s = String::from("$'");
    for p in pieces {
        match *p {
            AnsiPiece::Octal {
                digits,
                val,
                follow,
            } => {
                let v = match digits {
                    1 => (val % 7) + 1,
                    2 => (val % 0o77).max(1),
                    _ => val.max(1),
                };
                match digits {
                    1 => s.push_str(&format!("\\{v:o}{follow}")),
                    2 => s.push_str(&format!("\\{v:02o}{follow}")),
                    _ => s.push_str(&format!("\\{v:03o}{follow}")),
                }
            }
            AnsiPiece::Hex { upper, val, follow } => {
                if upper {
                    s.push_str(&format!("\\x{val:02X}{follow}"));
                } else {
                    s.push_str(&format!("\\x{val:02x}{follow}"));
                }
            }
            AnsiPiece::Plain(c) => s.push(c),
        }
    }
    s.push('\'');
    s
}

proptest! {
    #![proptest_config(prop_cfg(24))]

    #[test]
    fn prop_01_ansi_c_octal_and_hex_escapes(
        batch in prop::collection::vec(prop::collection::vec(ansi_piece_strat(), 1..=6), 3..=6)
    ) {
        let snippets: Vec<String> = batch
            .iter()
            .map(|pieces| {
                let lit = render_ansi_c(pieces);
                format!("local v={lit}; printf '%s|%d\\n' \"$v\" \"${{#v}}\"")
            })
            .collect();
        assert_zsh_batch_parity("65e0807_ansi_c", &snippets)?;
    }

    // -----------------------------------------------------------------------
    // 2. Commit 7aa5c7c: loop exit status, assoc arrays, bare [ ... ]
    // -----------------------------------------------------------------------

    #[test]
    fn prop_02_loop_exit_status_assoc_and_bare_bracket(
        cases in prop::collection::vec(
            (
                0u8..=2,           // loop kind: 0=while, 1=until, 2=for
                0u8..=5,           // iteration count
                0u8..=4,           // body exit code on final iter
                prop::collection::vec(("[a-z][a-z0-9_-]{0,5}", safe_token()), 1..=4),
                "[a-z0-9_]{1,4}",  // bare bracket body
            ),
            3..=5,
        )
    ) {
        let mut snippets = Vec::with_capacity(cases.len());
        for (kind, iters, body_rc, pairs, br) in cases {
            let loop_snippet = match kind {
                0 => format!(
                    "local i=0; while (( i < {iters} )); do (( i += 1 )); (exit {body_rc}); done; local lrc=$?"
                ),
                1 => format!(
                    "local i=0; until (( i >= {iters} )); do (( i += 1 )); (exit {body_rc}); done; local lrc=$?"
                ),
                _ => {
                    let items: Vec<String> = (1..=iters).map(|k| k.to_string()).collect();
                    let list = items.join(" ");
                    format!(
                        "for x in {list}; do (exit {body_rc}); done; local lrc=$?"
                    )
                }
            };
            let mut assoc = String::from("typeset -A m=(");
            for (k, v) in &pairs {
                assoc.push_str(&format!(" {} {}", sq(k), sq(v)));
            }
            assoc.push_str(" ); ");
            let k0 = &pairs[0].0;
            let snippet = format!(
                "{loop_snippet}\n{assoc}local b=[{br}]\nprint -r -- \"$lrc|${{#m}}|${{m[{}]}}|${{(j:,:)${{(@ok)m}}}}|$b\"",
                k0
            );
            snippets.push(snippet);
        }
        assert_zsh_batch_parity_env("7aa5c7c_loop_assoc_bracket", &snippets, &[("LC_ALL", "C")])?;
    }

    // -----------------------------------------------------------------------
    // 3. Commit 4526839: comments and $0 tracking across source / -c
    // -----------------------------------------------------------------------

    #[test]
    fn prop_03_comments_and_arg0_source_tracking(
        arg0 in "[a-zA-Z][a-zA-Z0-9_.-]{1,10}",
        comment1 in "[a-zA-Z0-9 _:-]{0,20}",
        comment2 in "[a-zA-Z0-9 _:-]{0,20}",
        val in safe_token(),
    ) {
        let tmp = make_temp_dir("arg0");
        let inc = tmp.join("sub.zsh");
        let inc_body = format!(
            "# {comment1}\nprint -r -- \"inc:${{0}}:{val}\" # {comment2}\n"
        );
        fs::write(&inc, inc_body).expect("write source file");
        let script = format!(
            "print -r -- \"top:$0\" # {comment1}\nsource {}\nprint -r -- \"after:$0\"\n",
            sq(&inc.display().to_string()),
        );
        let res = assert_zsh_single_parity("4526839_comments_arg0", &["-fc", &script, &arg0]);
        let _ = fs::remove_dir_all(&tmp);
        res?;
    }

    // -----------------------------------------------------------------------
    // 4. Commit 5639959: empty {} fn, numeric positional assign, ${#arr:#pat}
    // -----------------------------------------------------------------------

    #[test]
    fn prop_04_empty_fn_positional_and_array_filter(
        cases in prop::collection::vec(
            (
                prop::collection::vec("[a-z]{1,4}[0-9]{0,2}", 1..=6),
                prop_oneof![Just("a*"), Just("*0*"), Just("?"), Just("b*"), Just("*")],
                1usize..=4,
                safe_token(),
            ),
            3..=5,
        )
    ) {
        let mut snippets = Vec::with_capacity(cases.len());
        for (items, pat, pos_idx, replacement) in cases {
            let arr_elems: Vec<String> = items.iter().map(|s| sq(s)).collect();
            let snippet = format!(
                "empty_fn() {{}}\nempty_fn; local erc=$?\nset -- {}\n{pos_idx}={}\nlocal -a a=({})\nprint -r -- \"$erc|$#|${{(j:,:)@}}|${{#a:#{pat}}}|${{(j:,:)${{(@)a:#{pat}}}}}\"",
                arr_elems.join(" "),
                sq(&replacement),
                arr_elems.join(" "),
            );
            snippets.push(snippet);
        }
        assert_zsh_batch_parity("5639959_empty_fn_pos_filter", &snippets)?;
    }

    // -----------------------------------------------------------------------
    // 5. Commit 437be1c: set -A, OPTIND=1, :a/:A path modifiers, shift
    // -----------------------------------------------------------------------

    #[test]
    fn prop_05_set_a_optind_path_modifiers_and_shift(
        cases in prop::collection::vec(
            (
                prop::collection::vec(safe_token(), 1..=6),
                0usize..=7,
                prop::collection::vec(prop_oneof![Just("-a"), Just("-b"), Just("-c")], 1..=3),
                prop::collection::vec("[a-z]{1,5}", 1..=3),
            ),
            3..=5,
        )
    ) {
        let mut snippets = Vec::with_capacity(cases.len());
        for (elems, shift_n, flags, segs) in cases {
            let qelems: Vec<String> = elems.iter().map(|s| sq(s)).collect();
            let rel_path = format!("/tmp/{}/../{}", segs.join("/"), segs[0]);
            let flag_list = flags.join(" ");
            let snippet = format!(
                "set -A arr {}\nlocal n0=${{#arr}}\nset -- {}\nshift {shift_n} 2>/dev/null; local shrc=$?\nlocal rem=\"${{(j:,:)@}}\"\nset -- {flag_list}\nOPTIND=1; local seen=''\nwhile getopts 'abc' opt; do seen+=\"$opt\"; done\nOPTIND=1; local seen2=''\nwhile getopts 'abc' opt; do seen2+=\"$opt\"; done\nlocal p={}\nprint -r -- \"$n0|${{(j:,:)arr}}|$shrc|$rem|$seen|$seen2|${{p:a}}|${{p:A}}\"",
                qelems.join(" "),
                qelems.join(" "),
                sq(&rel_path),
            );
            snippets.push(snippet);
        }
        assert_zsh_batch_parity("437be1c_set_a_optind_mod_shift", &snippets)?;
    }

    // -----------------------------------------------------------------------
    // 6. Commits c9608de, 06b4ff6, 7fca1e0, 275d7b4, 5fe9f8d:
    //    parameter expansions, flags, :/ replace, slices
    // -----------------------------------------------------------------------

    #[test]
    fn prop_06_param_expansions_flags_and_slices(
        cases in prop::collection::vec(
            (
                safe_text(),
                prop_oneof![Just("a*"), Just("*a"), Just("*_"), Just("a"), Just("?"), Just("b*")],
                prop_oneof![Just("X"), Just(""), Just("ab")],
                prop::collection::vec("[a-z0-9_-]{0,6}", 1..=5),
                -6isize..=6,
                -6isize..=6,
                any::<bool>(),
            ),
            3..=5,
        )
    ) {
        let mut snippets = Vec::with_capacity(cases.len());
        for (text, pat, rep, arr, a, b, is_set) in cases {
            let qarr: Vec<String> = arr.iter().map(|s| sq(s)).collect();
            let set_stmt = if is_set {
                format!("local maybe={}", sq(&text))
            } else {
                String::from("unset maybe")
            };
            let multi = arr.join("\n");
            // Exclude `?` on non-ASCII strings here (tracked verbatim in
            // `known_gap_utf8_qmark_pattern` below so the bug is preserved, not hidden).
            let eff_pat = if pat == "?" && !text.is_ascii() { "a*" } else { pat };
            let snippet = format!(
                "local s={}\n{set_stmt}\nlocal -a arr=({})\nlocal ml={}\nprint -r -- \"${{#s}}|${{+maybe}}|${{s#{eff_pat}}}|${{s##{eff_pat}}}|${{s%{eff_pat}}}|${{s%%{eff_pat}}}\"\nprint -r -- \"${{s/{eff_pat}/{rep}}}|${{s//{eff_pat}/{rep}}}|${{(j:,:)${{(@)arr:/{pat}/{rep}}}}}\"\nlocal -a lines=(${{(f)ml}})\nlocal -a sp=(${{(s:_:)s}})\nprint -r -- \"${{#lines}}|${{(j:|:)arr}}|${{#sp}}|${{(q)s}}|${{s[{a},{b}]}}\"",
                sq(&text),
                qarr.join(" "),
                sq(&multi),
            );
            snippets.push(snippet);
        }
        assert_zsh_batch_parity("param_expansions_and_slices", &snippets)?;
    }

    // -----------------------------------------------------------------------
    // 7. Commit dd52fa9: disabled KSH_GLOB extglob literal fallthrough
    // -----------------------------------------------------------------------

    #[test]
    fn prop_07_disabled_ksh_glob_extglob_literal(
        cases in prop::collection::vec(
            (
                prop::sample::select(vec![
                    "a", "b", "ab", "@(a|b)", "+(x)", "xx", "!(y)", "z", "?(w)", "*(k)",
                ]),
                prop::sample::select(vec!["@(a|b)", "+(x)", "!(y)", "?(w)", "*(k)"]),
            ),
            4..=8,
        )
    ) {
        let mut snippets = Vec::with_capacity(cases.len());
        for (cand, pat) in cases {
            let snippet = format!(
                "setopt localoptions no_ksh_glob\nlocal s={}\n[[ $s == {pat} ]]; local r1=$?\nlocal -a m=(${{(M)s:#{pat}}})\nprint -r -- \"$r1|${{#m}}\"",
                sq(cand),
            );
            snippets.push(snippet);
        }
        assert_zsh_batch_parity("dd52fa9_disabled_ksh_glob", &snippets)?;
    }

    // -----------------------------------------------------------------------
    // 8. Commit 67f6e96: typeset -i / typeset -F empty vs numeric RHS
    // -----------------------------------------------------------------------

    #[test]
    fn prop_08_typeset_int_float_empty_and_numeric_rhs(
        cases in prop::collection::vec(
            (
                any::<bool>(),      // true => -i, false => -F
                0u8..=3,            // 0=empty "", 1=unset rhs, 2=int, 3=decimal
                -500i64..=500,
                0u32..=999,
            ),
            4..=8,
        )
    ) {
        let mut snippets = Vec::with_capacity(cases.len());
        for (is_int, mode, whole, frac) in cases {
            let flag = if is_int { "-i" } else { "-F 3" };
            let decl = match mode {
                0 => format!("typeset {flag} v=''"),
                1 => format!("typeset {flag} v="),
                2 => format!("typeset {flag} v={whole}"),
                _ => {
                    if is_int {
                        format!("typeset {flag} v={whole}")
                    } else {
                        format!("typeset {flag} v={whole}.{frac:03}")
                    }
                }
            };
            let snippet = format!("{decl}; local rc=$?; print -r -- \"$rc|$v\"");
            snippets.push(snippet);
        }
        assert_zsh_batch_parity("67f6e96_typeset_int_float", &snippets)?;
    }

    // -----------------------------------------------------------------------
    // 9. Commits 7af0de8 & f29b0f9: array literals, brace ranges, comments, aliases
    // -----------------------------------------------------------------------

    #[test]
    fn prop_09_array_literal_parsing_and_aliases(
        cases in prop::collection::vec(
            (
                0i32..=6,
                0i32..=6,
                safe_token(),
                safe_token(),
                "[a-z ]{1,12}",
            ),
            3..=5,
        )
    ) {
        let mut snippets = Vec::with_capacity(cases.len());
        for (lo, hi, tok1, tok2, comment) in cases {
            let snippet = format!(
                "alias normal_al='WRONG_NORMAL'\nalias -g GLOBAL_AL='g1 g2'\nlocal -a a=(\n  {{{lo}..{hi}}}\n  # {comment}\n  normal_al\n  GLOBAL_AL\n  $(print -r -- {})\n  {}\n)\nprint -r -- \"${{#a}}|${{(j:,:)a}}\"\nunalias normal_al GLOBAL_AL",
                sq(&tok1),
                sq(&tok2),
            );
            snippets.push(snippet);
        }
        assert_zsh_batch_parity("7af0de8_array_literal_aliases", &snippets)?;
    }
}

// ---------------------------------------------------------------------------
// 10. Commits 0390c2f & 8bbe2ba: bytecode codec / rkyv fuzz property (in-process)
// ---------------------------------------------------------------------------

fn sample_valid_bundle() -> (Vec<u8>, FileStamp, &'static [u8]) {
    let source = b"(( 1 + 2 ))\n";
    let mut interner = Interner::new();
    let _ = interner.intern_str("x");
    let mut unit = HirUnit::new(DialectId::Zsh);
    unit.source = Some(SmallBytes::from_slice(source));
    let sp = Span::new(SourceId(0), 0, source.len() as u32);
    let a = unit.alloc_arith(ArithExpr::Int(1), sp);
    let b = unit.alloc_arith(ArithExpr::Int(2), sp);
    let sum = unit.alloc_arith(
        ArithExpr::Binary {
            op: ArithBinOp::Add,
            lhs: a,
            rhs: b,
        },
        sp,
    );
    let root = unit.alloc_stmt(
        Stmt::ArithCmd {
            expr: sum,
            redirs: Default::default(),
        },
        sp,
    );
    unit.set_root(root);
    let chunk = compile_hir(Arc::new(unit)).expect("compile sample hir");
    let stamp = FileStamp::from_meta_and_bytes(
        FileMeta {
            dev: 1,
            ino: 2,
            size: source.len() as u64,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 42,
            is_file: true,
            ..FileMeta::default()
        },
        source,
    );
    let entry = CachedChunkRef {
        start_byte: 0,
        end_byte: source.len() as u32,
        syntax_opts: SyntaxOptions::for_dialect(DialectId::Zsh, false),
        alias_fingerprint: 0x1234,
        disabled_reswords_fp: 0x5678,
        chunk: &chunk,
    };
    let encoded = encode_bytecode_bundle(stamp, &[entry], &interner);
    (encoded, stamp, source)
}

proptest! {
    #![proptest_config(prop_cfg(256))]

    #[test]
    fn prop_10_bytecode_codec_fuzz_never_panics(
        raw in prop::collection::vec(any::<u8>(), 0..=512),
        flip_idx in 0usize..=1024,
        flip_mask in 1u8..=255,
        trunc_ratio in 0usize..=100,
        recompute_csum in any::<bool>(),
        trailing in prop::collection::vec(any::<u8>(), 1..=32),
    ) {
        let (valid, stamp, source) = sample_valid_bundle();
        let try_dec = |buf: &[u8], expected: Option<FileStamp>| {
            let mut interner = Interner::new();
            decode_bytecode_bundle(buf, expected, source, SourceId(0), &mut interner).is_err()
        };

        // 1. Arbitrary random bytes must cleanly return Err without panicking.
        prop_assert!(try_dec(&raw, None), "random bytes unexpectedly decoded");

        // 2. Truncated valid bundle must return Err without panicking.
        let cut = (valid.len() * trunc_ratio) / 101;
        prop_assert!(try_dec(&valid[..cut], Some(stamp)), "truncated bundle decoded");

        // 3. Bit-flipped bundle (optionally with recomputed checksum to reach rkyv bytecheck).
        let mut mutated = valid.clone();
        let pos = flip_idx % mutated.len();
        mutated[pos] ^= flip_mask;
        if recompute_csum && pos >= 72 && mutated.len() >= 24 {
            let new_csum = fast_hash64(&mutated[24..]);
            mutated[16..24].copy_from_slice(&new_csum.to_le_bytes());
        }
        let mut_err = try_dec(&mutated, None);
        if !recompute_csum {
            prop_assert!(mut_err, "bit-flipped bundle at byte {pos} bypassed checksum");
        }

        // 4. Trailing garbage bytes appended to a valid bundle must return Err.
        let mut with_trail = valid;
        with_trail.extend_from_slice(&trailing);
        prop_assert!(try_dec(&with_trail, Some(stamp)), "trailing garbage decoded");
    }

    // -----------------------------------------------------------------------
    // 11. Commit f29b0f9: verify_mir LocalSlot type-mismatch rejection
    // -----------------------------------------------------------------------

    #[test]
    fn prop_11_verify_mir_rejects_slot_type_mismatches(
        slot_tys in prop::collection::vec(
            prop::sample::select(vec![
                MirTy::Int64,
                MirTy::Float64,
                MirTy::Bool,
                MirTy::Status,
                MirTy::Bytes,
                MirTy::Fields,
                MirTy::RedirPlan,
                MirTy::DynVal,
            ]),
            1..=8,
        ),
        pick in 0usize..8,
        op_kind in 0u8..5,
    ) {
        let mut interner = Interner::new();
        let span = Span::new(SourceId(0), 0, 1);
        let mut b = MirBuilder::new(None, DialectId::Zsh);
        let mut slots = Vec::with_capacity(slot_tys.len());
        for (idx, ty) in slot_tys.iter().copied().enumerate() {
            let sym = interner.intern_str(&format!("v{idx}"));
            slots.push(b.add_local(LocalSlotMeta {
                name: sym,
                speculated_ty: ty,
                escapes_to_dynamic: false,
            }));
        }
        let target_idx = pick % slots.len();
        let slot = slots[target_idx];
        let slot_ty = slot_tys[target_idx];
        let lit = b.add_literal("payload");
        let entry = b.create_block();
        b.switch_to_block(entry);

        let required_ty = match op_kind {
            0 => {
                let n = b.const_int(42, span);
                b.store_local_int(slot, n, span);
                let st = b.int_to_status(n, span);
                b.ret(st);
                MirTy::Int64
            }
            1 => {
                let raw = b.const_bytes(lit, span);
                b.store_local_bytes(slot, raw, span);
                let z = b.const_int(0, span);
                let st = b.int_to_status(z, span);
                b.ret(st);
                MirTy::Bytes
            }
            2 => {
                let v = b.load_local_int(slot, span);
                let st = b.int_to_status(v, span);
                b.ret(st);
                MirTy::Int64
            }
            3 => {
                let v = b.load_local_bytes(slot, span);
                let len = b.bytes_len(v, span);
                let st = b.int_to_status(len, span);
                b.ret(st);
                MirTy::Bytes
            }
            _ => {
                let raw = b.const_bytes(lit, span);
                let copied = b.bytes_copy(raw, slot, span);
                let len = b.bytes_len(copied, span);
                let st = b.int_to_status(len, span);
                b.ret(st);
                MirTy::Bytes
            }
        };

        let func = b.try_finish().expect("terminated MIR function");
        let verified = verify_mir(&func);
        if slot_ty == required_ty {
            prop_assert_eq!(verified, Ok(()));
        } else {
            prop_assert!(
                matches!(
                    verified,
                    Err(MirVerifyError::TypeMismatch { expected, actual, .. })
                        if expected == slot_ty && actual == required_ty
                ),
                "expected TypeMismatch(expected={slot_ty:?}, actual={required_ty:?}), got {verified:?}"
            );
        }
    }
}

// ===========================================================================
// Confirmed real `osh` gaps discovered by property testing (verifiable via
// `cargo nextest run -p osh --test bug_properties --run-ignored only`)
// ===========================================================================

#[test]
#[ignore = "KNOWN_GAP: (j:sep:) applies after :#pat and :/pat/rep in osh, unlike zsh 5.9.2"]
fn known_gap_join_before_filter_and_replace() {
    let script = "local -a a=('a' 'a0') b=('' ''); print -r -- \"${(j:,:)a:#*0*}|${(j:,:)b:/?/X}\"";
    let (z_out, _, z_rc) = run_shell_args(ZSH_BIN, &["-fc", script]);
    let (o_out, _, o_rc) = run_shell_args(OSH_BIN, &["-fc", script]);
    assert_eq!((o_rc, o_out), (z_rc, z_out));
}

#[test]
#[ignore = "KNOWN_GAP: ? glob in ${s#?}/${s%?}/${s/?/X} matches raw bytes instead of UTF-8 chars"]
fn known_gap_utf8_qmark_pattern() {
    let script = "local s='é'; print -r -- \"${#s}|${s#?}|${s%?}|${s/?/X}|${s//?/X}\"";
    let (z_out, _, z_rc) = run_shell_args(ZSH_BIN, &["-fc", script]);
    let (o_out, _, o_rc) = run_shell_args(OSH_BIN, &["-fc", script]);
    assert_eq!((o_rc, o_out), (z_rc, z_out));
}

#[test]
#[ignore = "KNOWN_GAP: ${(@ok)assoc} sorts by raw byte order instead of LC_COLLATE"]
fn known_gap_locale_collate_sort() {
    let script = "typeset -A m=( 'x_' '-' 'x0' '0' ); print -r -- \"${(j:,:)${(@ok)m}}\"";
    let (z_out, _, z_rc) =
        run_shell_args_env(ZSH_BIN, &["-fc", script], &[("LC_ALL", "en_US.UTF-8")]);
    let (o_out, _, o_rc) =
        run_shell_args_env(OSH_BIN, &["-fc", script], &[("LC_ALL", "en_US.UTF-8")]);
    assert_eq!((o_rc, o_out), (z_rc, z_out));
}

#[test]
#[ignore = "KNOWN_GAP: osh strips :p as a modifier on unbraced $0:p instead of keeping literal :p"]
fn known_gap_unbraced_colon_p_modifier() {
    let (z_out, _, z_rc) = run_shell_args(ZSH_BIN, &["-fc", "print -r -- \"$0:p\"", "my0"]);
    let (o_out, _, o_rc) = run_shell_args(OSH_BIN, &["-fc", "print -r -- \"$0:p\"", "my0"]);
    assert_eq!((o_rc, o_out), (z_rc, z_out));
}
