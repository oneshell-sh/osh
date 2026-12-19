use std::io;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_hir::{ReplaceMode, ZshGlobQualifier};
use osh_pattern::{
    CompiledPattern, GlobFsOpts, Pattern, PatternOpts, compile_pattern_bytes, expand_pathname_glob,
};
use osh_sys::{MockWorld, OsWorld};

#[test]
fn binary_and_embedded_nul_pattern_matching_and_trimming() {
    let pat: CompiledPattern = compile_pattern_bytes(b"ab\0", PatternOpts::default());
    assert!(matches!(pat, Pattern::Literal(_)));
    assert!(pat.is_match(b"ab\0"));
    assert!(!pat.is_match(b"ab\x01"));

    let raw = SmallBytes::from(b"ab\0payload_exceeding_22_inline_bytes\xff".as_slice());
    let trimmed = pat.trim_prefix(&raw, false);
    assert_eq!(trimmed.as_bytes(), b"payload_exceeding_22_inline_bytes\xff");
    assert!(raw.shares_backing(&trimmed));

    let wild = compile_pattern_bytes(b"*\xff", PatternOpts::default());
    assert!(wild.is_match(raw.as_bytes()));
    assert_eq!(
        wild.replace(b"ab\xffcd\xff", b"!", ReplaceMode::Suffix)
            .as_bytes(),
        b"!"
    );
}

#[test]
fn pathological_patterns_finish_without_exponential_blowup() {
    let linear = compile_pattern_bytes(b"*a*a*a*a*a*a*a*a*b", PatternOpts::default());
    let input = vec![b'a'; 64];
    assert!(!linear.is_match(&input));

    let repeat = compile_pattern_bytes(
        b"(a|aa)##b",
        PatternOpts {
            extended_glob: true,
            ..PatternOpts::default()
        },
    );
    assert!(!repeat.is_match(&input));
    let mut matching = input;
    matching.push(b'b');
    assert!(repeat.is_match(&matching));
}

#[test]
fn glob_fs_nocase_extended_ksh_sort_slice_and_nul_error() {
    let mut world = MockWorld::new();
    world.add_file("/dir/Alpha.RS", b"123456".to_vec());
    world.add_file("/dir/beta.rs", b"12".to_vec());
    world.add_file("/dir/notes.txt", b"1234".to_vec());
    world.chdir(&NulFreeBytes::new("/dir").unwrap()).unwrap();

    // Interior NUL in pattern returns InvalidInput.
    let nul_err = expand_pathname_glob(&world, b"a\0b*", GlobFsOpts::default()).unwrap_err();
    assert_eq!(nul_err.to_io_error().kind(), io::ErrorKind::InvalidInput);

    // Case-insensitive globbing matches Alpha.RS and beta.rs.
    let nc = expand_pathname_glob(
        &world,
        b"*.rs",
        GlobFsOpts {
            pattern: PatternOpts {
                nocase: true,
                ..PatternOpts::default()
            },
            ..GlobFsOpts::default()
        },
    )
    .unwrap();
    assert_eq!(
        nc,
        vec![SmallBytes::from("Alpha.RS"), SmallBytes::from("beta.rs")]
    );

    // Zsh EXTENDED_GLOB exclusion inside pathname glob.
    let ext = expand_pathname_glob(
        &world,
        b"*~*.txt",
        GlobFsOpts {
            pattern: PatternOpts {
                extended_glob: true,
                ..PatternOpts::default()
            },
            ..GlobFsOpts::default()
        },
    )
    .unwrap();
    assert_eq!(
        ext,
        vec![SmallBytes::from("Alpha.RS"), SmallBytes::from("beta.rs")]
    );

    // Ksh extglob negation inside pathname glob does not collide with qualifiers.
    let ksh = expand_pathname_glob(
        &world,
        b"!(*.txt)",
        GlobFsOpts {
            pattern: PatternOpts {
                ksh_glob: true,
                ..PatternOpts::default()
            },
            ..GlobFsOpts::default()
        },
    )
    .unwrap();
    assert_eq!(
        ksh,
        vec![SmallBytes::from("Alpha.RS"), SmallBytes::from("beta.rs")]
    );

    // Reverse name sort (On) and size sort (oL) + Slice.
    let rev = expand_pathname_glob(&world, b"*(On)", GlobFsOpts::default()).unwrap();
    assert_eq!(
        rev,
        vec![
            SmallBytes::from("notes.txt"),
            SmallBytes::from("beta.rs"),
            SmallBytes::from("Alpha.RS"),
        ]
    );

    let by_size = expand_pathname_glob(&world, b"*(oL)", GlobFsOpts::default()).unwrap();
    assert_eq!(
        by_size,
        vec![
            SmallBytes::from("beta.rs"),
            SmallBytes::from("notes.txt"),
            SmallBytes::from("Alpha.RS"),
        ]
    );

    let sliced = expand_pathname_glob(
        &world,
        b"*",
        GlobFsOpts {
            qualifiers: vec![
                ZshGlobQualifier::SortBy {
                    key: b'L',
                    reverse: false,
                },
                ZshGlobQualifier::Slice {
                    start: 1,
                    end: Some(2),
                },
            ],
            ..GlobFsOpts::default()
        },
    )
    .unwrap();
    assert_eq!(
        sliced,
        vec![SmallBytes::from("beta.rs"), SmallBytes::from("notes.txt")]
    );
}

#[test]
fn anchored_replace_handles_large_inputs_false_starts_and_overlaps() {
    let ext = PatternOpts {
        extended_glob: true,
        ..PatternOpts::default()
    };
    let pat = compile_pattern_bytes(b"builtin[[:space:]]##compadd", ext);
    let mut big = Vec::with_capacity(12_000);
    big.extend_from_slice(b"builtin echo start; ");
    for _ in 0..300 {
        big.extend_from_slice(b"local x=1; builtin typeset y=2; ");
    }
    big.extend_from_slice(b"builtin   \tcompadd -a foo; ");
    for _ in 0..100 {
        big.extend_from_slice(b"compadd bar; builtin nope; ");
    }
    big.extend_from_slice(b"builtin compadd -Q baz");

    let out = pat.replace(&big, b"-ftb-compadd", ReplaceMode::All);
    assert!(out.as_bytes().starts_with(b"builtin echo start; "));
    assert!(
        out.as_bytes()
            .windows(b"-ftb-compadd -a foo; ".len())
            .any(|w| w == b"-ftb-compadd -a foo; ")
    );
    assert!(out.as_bytes().ends_with(b"-ftb-compadd -Q baz"));
    assert!(
        !out.as_bytes()
            .windows(b"builtin compadd".len())
            .any(|w| w == b"builtin compadd")
    );

    // Self-overlapping trailing literal (`aa` inside `aaa`).
    let overlap = compile_pattern_bytes(b"x[0-9]##aa", ext);
    assert_eq!(
        overlap
            .replace(b"x12aaa y x3aa", b"Z", ReplaceMode::All)
            .as_bytes(),
        b"Za y Z"
    );

    // Nocase and first_bytes-anchored patterns.
    let nocase_ext = PatternOpts {
        extended_glob: true,
        nocase: true,
        ..PatternOpts::default()
    };
    let nc = compile_pattern_bytes(b"builtin[[:space:]]##compadd", nocase_ext);
    assert_eq!(
        nc.replace(b"BUILTIN  CompAdd ok", b"REPL", ReplaceMode::First)
            .as_bytes(),
        b"REPL ok"
    );

    let ws_pat = compile_pattern_bytes(b"[[:space:]]##foo", ext);
    assert_eq!(
        ws_pat
            .replace(b"bar   foo baz\tfoo!", b"_F", ReplaceMode::All)
            .as_bytes(),
        b"bar_F baz_F!"
    );

    let alt_pat = compile_pattern_bytes(b"(foo|foobar)[0-9]##end", ext);
    assert_eq!(
        alt_pat
            .replace(b"foo nope foobar99end foo1end", b"X", ReplaceMode::All)
            .as_bytes(),
        b"foo nope X X"
    );
}
