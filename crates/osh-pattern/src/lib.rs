#![forbid(unsafe_code)]

//! Precompiled shell pattern matching, zero-copy trim/replace fast paths,
//! Zsh `EXTENDED_GLOB` + Ksh `extglob`, and [`osh_sys::OsWorld`] pathname expansion.
//!
//! # Examples
//!
//! ```
//! use osh_core::SmallBytes;
//! use osh_hir::ReplaceMode;
//! use osh_pattern::{Pattern, PatternOpts, compile_pattern_bytes};
//!
//! let pat = compile_pattern_bytes(b"foo_", PatternOpts::default());
//! assert!(matches!(pat, Pattern::Literal(_)));
//!
//! let text = SmallBytes::from("foo_payload_longer_than_22_inline_bytes");
//! let trimmed = pat.trim_prefix(&text, false);
//! assert_eq!(trimmed, "payload_longer_than_22_inline_bytes");
//! assert!(text.shares_backing(&trimmed));
//!
//! let ext = compile_pattern_bytes(
//!     b"*.rs~test_*",
//!     PatternOpts {
//!         extended_glob: true,
//!         ..PatternOpts::default()
//!     },
//! );
//! assert!(ext.is_match(b"main.rs"));
//! assert!(!ext.is_match(b"test_main.rs"));
//!
//! let sub = compile_pattern_bytes(b"a*", PatternOpts::default());
//! assert_eq!(sub.replace(b"zz_abc", b"X", ReplaceMode::First), "zz_X");
//! ```

pub mod compiled;
pub mod glob_fs;
pub mod matcher;
pub mod regex;

pub use compiled::{
    CompiledPattern, GlobProgram, Pattern, PatternCompileFlags, PatternEnv, PatternOpts,
    compile_pattern_bytes, compile_pattern_bytes_cached, compile_pattern_bytes_full,
    compile_pattern_bytes_with_env, escape_pattern_bytes, parse_numeric_range, pattern_disable,
};
pub use glob_fs::{
    GlobFsOpts, Recursion, expand_pathname_glob, expand_pathname_glob_with_eval,
    has_inline_qualifiers, strip_inline_qualifiers_prefix,
};
pub use regex::MatchCaptures;

/// Scans unescaped `(#...)` glob flag groups outside `[...]` and returns `(has_b, has_m)`.
#[must_use]
pub fn has_backref_or_match_flag(pat: &[u8]) -> (bool, bool) {
    let mut has_b = false;
    let mut has_m = false;
    let mut in_bracket = false;
    let mut i = 0usize;
    while i < pat.len() {
        if pat[i] == b'\\' {
            i = (i + 2).min(pat.len());
            continue;
        }
        if in_bracket {
            if pat[i..].starts_with(b"[:")
                && let Some(rel) = pat[i + 2..].windows(2).position(|w| w == b":]")
            {
                i += 2 + rel + 2;
                continue;
            }
            if pat[i] == b']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        if pat[i] == b'[' {
            in_bracket = true;
            i += 1;
            if pat.get(i) == Some(&b'^') || pat.get(i) == Some(&b'!') {
                i += 1;
            }
            if pat.get(i) == Some(&b']') {
                i += 1;
            }
            continue;
        }
        if pat[i..].starts_with(b"(#")
            && let Some(rel) = pat[i + 2..].iter().position(|&c| c == b')')
        {
            let body = &pat[i + 2..i + 2 + rel];
            if body.first() != Some(&b'q') {
                if body.contains(&b'b') {
                    has_b = true;
                }
                if body.contains(&b'm') {
                    has_m = true;
                }
            }
            i += 2 + rel + 1;
            continue;
        }
        i += 1;
    }
    (has_b, has_m)
}

#[cfg(test)]
mod tests {
    use osh_core::{NulFreeBytes, SmallBytes};
    use osh_hir::{ReplaceMode, ZshGlobQualifier};
    use osh_sys::{FdIo, FsOps, HostInfo, MockWorld};

    use super::*;

    #[test]
    fn backref_and_match_flag_scanner() {
        assert_eq!(has_backref_or_match_flag(b"foo*"), (false, false));
        assert_eq!(has_backref_or_match_flag(b"(#b)(a*)"), (true, false));
        assert_eq!(has_backref_or_match_flag(b"(#m)*"), (false, true));
        assert_eq!(has_backref_or_match_flag(b"(#bm)*"), (true, true));
        assert_eq!(has_backref_or_match_flag(b"\\(#b)foo"), (false, false));
        assert_eq!(has_backref_or_match_flag(b"[(#bm)]"), (false, false));
        assert_eq!(has_backref_or_match_flag(b"(#q1,2)"), (false, false));
    }

    fn ext_opts() -> PatternOpts {
        PatternOpts {
            extended_glob: true,
            ..PatternOpts::default()
        }
    }

    fn ksh_opts() -> PatternOpts {
        PatternOpts {
            ksh_glob: true,
            ..PatternOpts::default()
        }
    }

    #[test]
    fn fast_path_classification_and_zero_copy_trims() {
        let lit = compile_pattern_bytes(b"prefix_", PatternOpts::default());
        assert!(matches!(lit, Pattern::Literal(_)));
        assert!(lit.is_match(b"prefix_"));
        assert!(!lit.is_match(b"prefix_x"));

        let escaped = compile_pattern_bytes(b"a\\*b\\?c", PatternOpts::default());
        assert_eq!(escaped, Pattern::Literal(SmallBytes::from("a*b?c")));
        assert!(escaped.is_match(b"a*b?c"));
        assert!(!escaped.is_match(b"axbyc"));

        let pw = compile_pattern_bytes(b"*.rs", PatternOpts::default());
        assert_eq!(
            pw,
            Pattern::PrefixWildcard {
                suffix: SmallBytes::from(".rs")
            }
        );
        assert!(pw.is_match(b"lib.rs"));
        assert!(!pw.is_match(b"lib.txt"));

        let sw = compile_pattern_bytes(b"foo*", PatternOpts::default());
        assert_eq!(
            sw,
            Pattern::SuffixWildcard {
                prefix: SmallBytes::from("foo")
            }
        );
        assert!(sw.is_match(b"foobar"));
        assert!(!sw.is_match(b"barfoo"));

        let ct = compile_pattern_bytes(b"*mid*", PatternOpts::default());
        assert_eq!(ct, Pattern::Contains(SmallBytes::from("mid")));
        assert!(ct.is_match(b"xxmidyy"));
        assert!(!ct.is_match(b"xxyy"));

        // Verify zero-copy O(1) slice sharing on heap-backed SmallBytes.
        let heap = SmallBytes::from("prefix_middle_segment_longer_than_22_bytes_suffix");
        assert!(!heap.is_inline());
        let p_trimmed = lit.trim_prefix(&heap, false);
        assert_eq!(p_trimmed, "middle_segment_longer_than_22_bytes_suffix");
        assert!(heap.shares_backing(&p_trimmed));

        let suf_lit = compile_pattern_bytes(b"_suffix", PatternOpts::default());
        let s_trimmed = suf_lit.trim_suffix(&p_trimmed, true);
        assert_eq!(s_trimmed, "middle_segment_longer_than_22_bytes");
        assert!(heap.shares_backing(&s_trimmed));
    }

    #[test]
    fn shortest_and_longest_prefix_and_suffix_trims() {
        let path = SmallBytes::from("foo/bar/baz");
        let slash_pre = compile_pattern_bytes(b"*/", PatternOpts::default());
        assert_eq!(slash_pre.trim_prefix(&path, false), "bar/baz");
        assert_eq!(slash_pre.trim_prefix(&path, true), "baz");

        let slash_suf = compile_pattern_bytes(b"/*", PatternOpts::default());
        assert_eq!(slash_suf.trim_suffix(&path, false), "foo/bar");
        assert_eq!(slash_suf.trim_suffix(&path, true), "foo");

        let dots = SmallBytes::from("a.txt.txt");
        let star_txt = compile_pattern_bytes(b"*.txt", PatternOpts::default());
        assert_eq!(star_txt.trim_prefix(&dots, false), ".txt");
        assert_eq!(star_txt.trim_prefix(&dots, true), "");
        assert_eq!(star_txt.trim_suffix(&dots, false), "a.txt");
        assert_eq!(star_txt.trim_suffix(&dots, true), "");

        let mid = SmallBytes::from("abcbcd");
        let contains_bc = compile_pattern_bytes(b"*bc*", PatternOpts::default());
        assert_eq!(contains_bc.trim_prefix(&mid, false), "bcd");
        assert_eq!(contains_bc.trim_prefix(&mid, true), "");
        assert_eq!(contains_bc.trim_suffix(&mid, false), "abc");
        assert_eq!(contains_bc.trim_suffix(&mid, true), "");

        // General glob shortest vs longest with Zsh negation and exclusion.
        let neg = compile_pattern_bytes(b"^foo", ext_opts());
        let foobar = SmallBytes::from("foobar");
        assert_eq!(neg.trim_prefix(&foobar, false), "foobar");
        assert_eq!(neg.trim_prefix(&foobar, true), "");

        let excl = compile_pattern_bytes(b"a*~ab", ext_opts());
        let abc = SmallBytes::from("abc");
        assert_eq!(excl.trim_prefix(&abc, false), "bc");
        assert_eq!(excl.trim_prefix(&abc, true), "");

        // Star alone: shortest strips 0, longest strips all.
        let star = compile_pattern_bytes(b"*", PatternOpts::default());
        assert_eq!(star.trim_prefix(&abc, false), "abc");
        assert_eq!(star.trim_prefix(&abc, true), "");
        assert_eq!(star.trim_suffix(&abc, false), "abc");
        assert_eq!(star.trim_suffix(&abc, true), "");
    }

    #[test]
    fn replace_modes_first_all_prefix_suffix() {
        let lit = compile_pattern_bytes(b"bc", PatternOpts::default());
        assert_eq!(lit.replace(b"abcbcd", b"X", ReplaceMode::First), "aXbcd");
        assert_eq!(lit.replace(b"abcbcd", b"X", ReplaceMode::All), "aXXd");
        assert_eq!(lit.replace(b"abcbcd", b"X", ReplaceMode::Prefix), "abcbcd");
        assert_eq!(lit.replace(b"bcdef", b"X", ReplaceMode::Prefix), "Xdef");
        assert_eq!(lit.replace(b"abcbc", b"X", ReplaceMode::Suffix), "abcX");

        // Fast-path wildcard replacements match Zsh 5.9.2.
        let pw = compile_pattern_bytes(b"*.txt", PatternOpts::default());
        assert_eq!(
            pw.replace(b"a.txt.txt.bak", b"X", ReplaceMode::First),
            "X.bak"
        );
        assert_eq!(
            pw.replace(b"a.txt.txt.bak", b"X", ReplaceMode::All),
            "X.bak"
        );
        assert_eq!(
            pw.replace(b"a.txt.txt.bak", b"X", ReplaceMode::Prefix),
            "X.bak"
        );
        assert_eq!(
            pw.replace(b"a.txt.txt.bak", b"X", ReplaceMode::Suffix),
            "a.txt.txt.bak"
        );
        assert_eq!(pw.replace(b"a.txt.txt", b"X", ReplaceMode::Suffix), "X");

        let sw = compile_pattern_bytes(b"foo*", PatternOpts::default());
        assert_eq!(sw.replace(b"zz_foo_bar", b"X", ReplaceMode::First), "zz_X");
        assert_eq!(sw.replace(b"zz_foo_bar", b"X", ReplaceMode::Suffix), "zz_X");
        assert_eq!(
            sw.replace(b"zz_foo_bar", b"X", ReplaceMode::Prefix),
            "zz_foo_bar"
        );
        assert_eq!(sw.replace(b"foo_bar", b"X", ReplaceMode::Prefix), "X");

        // General glob replacements (leftmost longest + zero-length match safety).
        let bc_glob = compile_pattern_bytes(b"b*c", PatternOpts::default());
        assert_eq!(bc_glob.replace(b"abcbcd", b"X", ReplaceMode::First), "aXd");

        let a_star_b = compile_pattern_bytes(b"a*b", PatternOpts::default());
        assert_eq!(
            a_star_b.replace(b"abcbcd", b"X", ReplaceMode::Prefix),
            "Xcd"
        );

        let b_star_d = compile_pattern_bytes(b"b*d", PatternOpts::default());
        assert_eq!(b_star_d.replace(b"abcbcd", b"X", ReplaceMode::Suffix), "aX");

        let zero_rep = compile_pattern_bytes(b"z#", ext_opts());
        assert_eq!(zero_rep.replace(b"abc", b"X", ReplaceMode::All), "XaXbXc");
        assert_eq!(zero_rep.replace(b"abc", b"X", ReplaceMode::First), "Xabc");
        assert_eq!(zero_rep.replace(b"", b"X", ReplaceMode::All), "X");

        let a_rep = compile_pattern_bytes(b"a#", ext_opts());
        assert_eq!(a_rep.replace(b"aaa", b"X", ReplaceMode::All), "X");
    }

    #[test]
    fn char_classes_posix_classes_and_nocase() {
        let basic = compile_pattern_bytes(b"[abc][^0-9][!x-z]", PatternOpts::default());
        assert!(basic.is_match(b"a_a"));
        assert!(!basic.is_match(b"d_a"));
        assert!(!basic.is_match(b"a5a"));
        assert!(!basic.is_match(b"a_y"));

        // Literal ']' and '-' inside bracket expressions.
        let special = compile_pattern_bytes(b"[]a-]", PatternOpts::default());
        assert!(special.is_match(b"]"));
        assert!(special.is_match(b"a"));
        assert!(special.is_match(b"-"));
        assert!(!special.is_match(b"b"));

        let posix = compile_pattern_bytes(
            b"[[:alpha:]][[:digit:]][[:alnum:]][[:space:]][[:lower:]][[:upper:]][[:xdigit:]]",
            PatternOpts::default(),
        );
        assert!(posix.is_match(b"A7z\taBf"));
        assert!(!posix.is_match(b"17z\taBf"));
        assert!(!posix.is_match(b"A7z\taBg"));

        let nocase_opts = PatternOpts {
            nocase: true,
            ..PatternOpts::default()
        };
        let nc_lit = compile_pattern_bytes(b"Hello", nocase_opts);
        assert!(nc_lit.is_match(b"HELLO"));
        assert!(nc_lit.is_match(b"hello"));
        assert!(!nc_lit.is_match(b"world"));

        let nc_cls = compile_pattern_bytes(b"[^a-c]", nocase_opts);
        assert!(!nc_cls.is_match(b"a"));
        assert!(!nc_cls.is_match(b"B"));
        assert!(nc_cls.is_match(b"D"));
    }

    #[test]
    fn zsh_extended_glob_and_ksh_extglob() {
        // Default Zsh alternation (a|b).
        let alt = compile_pattern_bytes(b"file.(rs|toml|md)", PatternOpts::default());
        assert!(alt.is_match(b"file.rs"));
        assert!(alt.is_match(b"file.toml"));
        assert!(!alt.is_match(b"file.txt"));

        // Zsh EXTENDED_GLOB: x#, x##, ab# single-atom binding, nested nullable repeats.
        let rep0 = compile_pattern_bytes(b"ab#", ext_opts());
        assert!(rep0.is_match(b"a"));
        assert!(rep0.is_match(b"ab"));
        assert!(rep0.is_match(b"abbb"));
        assert!(!rep0.is_match(b"abab"));

        let rep1 = compile_pattern_bytes(b"(a|b)##", ext_opts());
        assert!(!rep1.is_match(b""));
        assert!(rep1.is_match(b"a"));
        assert!(rep1.is_match(b"abba"));
        assert!(!rep1.is_match(b"abc"));

        let nullable = compile_pattern_bytes(b"(a#)##b", ext_opts());
        assert!(nullable.is_match(b"b"));
        assert!(nullable.is_match(b"aaab"));
        assert!(!nullable.is_match(b"aaaaaaaaaaaaaaaaaaaa"));

        // Zsh EXTENDED_GLOB: ^pat negation and a~b exclusion + precedence.
        let neg = compile_pattern_bytes(b"^foo", ext_opts());
        assert!(!neg.is_match(b"foo"));
        assert!(neg.is_match(b"bar"));
        assert!(neg.is_match(b"foobar"));

        let mid_neg = compile_pattern_bytes(b"a^b", ext_opts());
        assert!(mid_neg.is_match(b"a"));
        assert!(mid_neg.is_match(b"ac"));
        assert!(!mid_neg.is_match(b"ab"));

        let excl = compile_pattern_bytes(b"foo*~*bar", ext_opts());
        assert!(excl.is_match(b"foo"));
        assert!(excl.is_match(b"foobaz"));
        assert!(!excl.is_match(b"foobar"));

        // ~ binds tighter than | in Zsh 5.9.2: (a|b~b|c) == a | (b~b) | c.
        let prec = compile_pattern_bytes(b"(a|b~b|c)", ext_opts());
        assert!(prec.is_match(b"a"));
        assert!(!prec.is_match(b"b"));
        assert!(prec.is_match(b"c"));

        // Zsh numeric range <1-10>.
        let num = compile_pattern_bytes(b"log_<1-10>.txt", PatternOpts::default());
        assert!(num.is_match(b"log_1.txt"));
        assert!(num.is_match(b"log_007.txt"));
        assert!(num.is_match(b"log_10.txt"));
        assert!(!num.is_match(b"log_0.txt"));
        assert!(!num.is_match(b"log_11.txt"));

        // Ksh/Bash extglob: ?(), *(), +(), @(), !().
        let k_q = compile_pattern_bytes(b"foo?(bar|baz)", ksh_opts());
        assert!(k_q.is_match(b"foo"));
        assert!(k_q.is_match(b"foobar"));
        assert!(!k_q.is_match(b"foobarbaz"));

        let k_star = compile_pattern_bytes(b"*(ab|c)", ksh_opts());
        assert!(k_star.is_match(b""));
        assert!(k_star.is_match(b"abccab"));
        assert!(!k_star.is_match(b"abd"));

        let k_plus = compile_pattern_bytes(b"+(a|b)", ksh_opts());
        assert!(!k_plus.is_match(b""));
        assert!(k_plus.is_match(b"a"));
        assert!(k_plus.is_match(b"bab"));

        let k_at = compile_pattern_bytes(b"@(foo|bar)", ksh_opts());
        assert!(k_at.is_match(b"foo"));
        assert!(k_at.is_match(b"bar"));
        assert!(!k_at.is_match(b"foobar"));

        let k_not = compile_pattern_bytes(b"!(foo|bar)", ksh_opts());
        assert!(!k_not.is_match(b"foo"));
        assert!(!k_not.is_match(b"bar"));
        assert!(k_not.is_match(b"baz"));
        assert!(k_not.is_match(b"foobar"));

        let k_mid_not = compile_pattern_bytes(b"foo!(bar)qux", ksh_opts());
        assert!(k_mid_not.is_match(b"fooqux"));
        assert!(k_mid_not.is_match(b"foobazqux"));
        assert!(!k_mid_not.is_match(b"foobarqux"));
    }

    #[test]
    fn mock_world_filesystem_globbing_globstar_dotfiles_and_qualifiers() {
        let mut world = MockWorld::new();
        world.add_dir("/proj/src/sub");
        world.add_dir("/proj/.git");
        world.add_file("/proj/root.rs", b"fn root() {}".to_vec());
        world.add_file("/proj/notes.txt", b"hello".to_vec());
        world.add_file("/proj/.hidden.rs", b"secret".to_vec());
        world.add_file("/proj/.git/config.rs", b"git".to_vec());
        world.add_file("/proj/src/lib.rs", b"lib".to_vec());
        world.add_file("/proj/src/sub/mod.rs", b"mod".to_vec());
        world.add_symlink("/proj/link.rs", "root.rs");
        world.chdir(&NulFreeBytes::new("/proj").unwrap()).unwrap();

        // Standard * omits dotfiles and sorts lexicographically.
        let top_rs = expand_pathname_glob(&world, b"*.rs", GlobFsOpts::default()).unwrap();
        assert_eq!(
            top_rs,
            vec![SmallBytes::from("link.rs"), SmallBytes::from("root.rs")]
        );

        // Explicit leading '.' matches dotfiles without dotglob.
        let dot_rs = expand_pathname_glob(&world, b".*.rs", GlobFsOpts::default()).unwrap();
        assert_eq!(dot_rs, vec![SmallBytes::from(".hidden.rs")]);

        // Globstar ** traverses 0, 1, 2+ levels and skips dot-dirs by default.
        let gs_opts = GlobFsOpts {
            recursion: Recursion::Component,
            ..GlobFsOpts::default()
        };
        let all_rs = expand_pathname_glob(&world, b"**/*.rs", gs_opts.clone()).unwrap();
        assert_eq!(
            all_rs,
            vec![
                SmallBytes::from("link.rs"),
                SmallBytes::from("root.rs"),
                SmallBytes::from("src/lib.rs"),
                SmallBytes::from("src/sub/mod.rs"),
            ]
        );

        // Globstar with (D) dotglob includes dotfiles and .git/.
        let dot_all = expand_pathname_glob(&world, b"**/*.rs(D)", gs_opts.clone()).unwrap();
        assert_eq!(
            dot_all,
            vec![
                SmallBytes::from(".git/config.rs"),
                SmallBytes::from(".hidden.rs"),
                SmallBytes::from("link.rs"),
                SmallBytes::from("root.rs"),
                SmallBytes::from("src/lib.rs"),
                SmallBytes::from("src/sub/mod.rs"),
            ]
        );

        // Qualifiers: (.) plain files, (/) dirs, (@) symlinks.
        let plain = expand_pathname_glob(&world, b"*(.)", GlobFsOpts::default()).unwrap();
        assert_eq!(
            plain,
            vec![SmallBytes::from("notes.txt"), SmallBytes::from("root.rs")]
        );

        let dirs = expand_pathname_glob(&world, b"*(/)", GlobFsOpts::default()).unwrap();
        assert_eq!(dirs, vec![SmallBytes::from("src")]);

        let dirs_with_slash = expand_pathname_glob(&world, b"*/", GlobFsOpts::default()).unwrap();
        assert_eq!(dirs_with_slash, vec![SmallBytes::from("src/")]);

        let symlinks = expand_pathname_glob(&world, b"*(@)", GlobFsOpts::default()).unwrap();
        assert_eq!(symlinks, vec![SmallBytes::from("link.rs")]);

        // Qualifiers via GlobFsOpts::qualifiers API.
        let opts_q = GlobFsOpts {
            qualifiers: vec![ZshGlobQualifier::DotGlob, ZshGlobQualifier::Directory],
            ..GlobFsOpts::default()
        };
        let all_dirs = expand_pathname_glob(&world, b"*", opts_q).unwrap();
        assert_eq!(
            all_dirs,
            vec![SmallBytes::from(".git"), SmallBytes::from("src")]
        );

        // NullGlob (N) returns empty vec; without (N) returns ENOENT ("nomatch").
        let empty = expand_pathname_glob(&world, b"*.nope(N)", GlobFsOpts::default()).unwrap();
        assert!(empty.is_empty());

        let err = expand_pathname_glob(&world, b"*.nope", GlobFsOpts::default()).unwrap_err();
        assert_eq!(err.context(), "nomatch");

        // Absolute path globbing.
        let abs = expand_pathname_glob(&world, b"/proj/src/**/*.rs", gs_opts).unwrap();
        assert_eq!(
            abs,
            vec![
                SmallBytes::from("/proj/src/lib.rs"),
                SmallBytes::from("/proj/src/sub/mod.rs"),
            ]
        );
    }

    #[test]
    fn zsh_complex_glob_qualifiers_and_trailing_tilde() {
        let mut world = MockWorld::new();
        let _ = world.umask(Some(0));
        world.add_dir("/comp");
        let flags = osh_sys::OpenFlags::WRITE_TRUNC;
        for (p, mode) in [
            ("/comp/_git", 0o644),
            ("/comp/_cargo", 0o664),
            ("/comp/_bad", 0o666),
            ("/comp/_bak~", 0o644),
            ("/comp/_git.zwc", 0o644),
            ("/comp/readme", 0o644),
        ] {
            let fd = world
                .open_fd(&NulFreeBytes::new(p).unwrap(), flags, mode)
                .unwrap();
            let _ = world.close_fd(fd);
        }

        // Trailing `~` in EXTENDED_GLOB alt/end is a literal tilde, not exclude-empty.
        let pat = compile_pattern_bytes(b"^([^_]*|*[\x3b|&]*|*~|*.zwc)", ext_opts());
        assert!(pat.is_match(b"_git"));
        assert!(pat.is_match(b"_cargo"));
        assert!(!pat.is_match(b"_bak~"));
        assert!(!pat.is_match(b"_git.zwc"));
        assert!(!pat.is_match(b"readme"));

        // Complex compaudit-style OR/negated/mode/uid qualifier list with (N).
        let uid = world.uid();
        let secure_q = format!("/comp/_git(N-f:g+w:,-f:o+w:,-^u0u{uid})");
        assert!(has_inline_qualifiers(secure_q.as_bytes(), false, true));
        let res = expand_pathname_glob(&world, secure_q.as_bytes(), GlobFsOpts::default()).unwrap();
        assert!(res.is_empty());

        let gw_q = format!("/comp/_*(N-f:g+w:,-f:o+w:,-^u0u{uid})");
        let insecure =
            expand_pathname_glob(&world, gw_q.as_bytes(), GlobFsOpts::default()).unwrap();
        assert_eq!(
            insecure,
            vec![
                SmallBytes::from("/comp/_bad"),
                SmallBytes::from("/comp/_cargo")
            ]
        );

        // History modifier :t inside inline glob qualifiers.
        let tails = expand_pathname_glob(&world, b"/comp/_*(N:t)", GlobFsOpts::default()).unwrap();
        assert!(tails.contains(&SmallBytes::from("_git")));
        assert!(tails.contains(&SmallBytes::from("_cargo")));
    }

    #[test]
    fn sh_glob_and_disabled_pattern_operators() {
        let sh = PatternOpts {
            sh_glob: true,
            ..PatternOpts::default()
        };
        let p_group = compile_pattern_bytes(b"a(b|c)", sh);
        assert!(p_group.is_match(b"a(b|c)"));
        assert!(!p_group.is_match(b"ab"));

        let p_range = compile_pattern_bytes(b"a<1-10>", sh);
        assert!(p_range.is_match(b"a<1-10>"));
        assert!(!p_range.is_match(b"a9"));

        let dis_star = PatternCompileFlags {
            disabled_mask: pattern_disable::mask_from_bytes([b"*".as_slice()]),
            ..PatternCompileFlags::default()
        };
        let p_star = compile_pattern_bytes_full(
            b"f*g",
            PatternOpts::default(),
            PatternEnv::default(),
            dis_star,
        );
        assert!(p_star.is_match(b"f*g"));
        assert!(!p_star.is_match(b"forthcoming"));

        let dis_ksh = PatternCompileFlags {
            disabled_mask: pattern_disable::mask_from_bytes([b"@(".as_slice()]),
            ..PatternCompileFlags::default()
        };
        let p_ksh = compile_pattern_bytes_full(
            b"@(panic|scramble)",
            ksh_opts(),
            PatternEnv::default(),
            dis_ksh,
        );
        assert!(p_ksh.is_match(b"@panic"));
        assert!(!p_ksh.is_match(b"scramble"));
        assert!(!p_ksh.is_match(b"@(panic|scramble)"));
    }

    #[test]
    fn extended_glob_inline_nocase_and_utf8_qmark() {
        let p_i = compile_pattern_bytes(b"(#i)foo", ext_opts());
        assert!(p_i.is_match(b"FOO"));
        assert!(p_i.is_match(b"FoO"));
        assert!(p_i.is_match(b"foo"));

        let p_cap_i = compile_pattern_bytes(b"(#I)foo", ext_opts());
        assert!(p_cap_i.is_match(b"foo"));
        assert!(!p_cap_i.is_match(b"FOO"));

        let p_scoped = compile_pattern_bytes(b"((#i)foo)bar", ext_opts());
        assert!(p_scoped.is_match(b"FOObar"));
        assert!(!p_scoped.is_match(b"FOOBAR"));

        let p_override = compile_pattern_bytes(
            b"(#I)foo",
            PatternOpts {
                extended_glob: true,
                nocase: true,
                ..PatternOpts::default()
            },
        );
        assert!(p_override.is_match(b"foo"));
        assert!(!p_override.is_match(b"FOO"));

        let q = compile_pattern_bytes(b"?", PatternOpts::default()).with_multibyte(true);
        let e_acute = SmallBytes::from("é");
        assert!(q.is_match(e_acute.as_bytes()));
        assert_eq!(q.trim_prefix(&e_acute, false), "");
        assert_eq!(q.trim_suffix(&e_acute, false), "");
        assert_eq!(q.replace(e_acute.as_bytes(), b"X", ReplaceMode::First), "X");
        assert_eq!(q.replace(e_acute.as_bytes(), b"X", ReplaceMode::All), "X");
        let mixed = SmallBytes::from("aé中");
        assert_eq!(q.trim_prefix(&mixed, false), "é中");
        assert_eq!(q.trim_suffix(&mixed, false), "aé");
        assert_eq!(q.replace(mixed.as_bytes(), b"X", ReplaceMode::All), "XXX");
    }
}
