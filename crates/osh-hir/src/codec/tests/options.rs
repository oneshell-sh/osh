use super::*;

#[test]
fn syntax_options_pack_round_trip() {
    let make = |dialect, alias_mode, v| SyntaxOptions {
        dialect,
        alias_mode,
        extended_glob: v,
        ksh_glob: v,
        rc_quotes: v,
        short_loops: v,
        interactive_comments: v,
        ignore_braces: v,
        process_subst: v,
        sh_glob: v,
        posix_aliases: v,
        posix_strings: v,
        alias_func_def: v,
        ignore_close_braces: v,
        csh_junkie_loops: v,
        csh_junkie_quotes: v,
        short_repeat: v,
        ksh_typeset: v,
        posix_identifiers: v,
    };
    for dialect in [
        DialectId::Zsh,
        DialectId::Posix,
        DialectId::Bash,
        DialectId::Fish,
    ] {
        for alias_mode in [
            AliasMode::Disabled,
            AliasMode::CommandPosition,
            AliasMode::GlobalAndSuffix,
        ] {
            let mut opts = SyntaxOptions::for_dialect(dialect, false);
            opts.alias_mode = alias_mode;
            assert_eq!(unpack_syntax_options(pack_syntax_options(opts)), Ok(opts));
        }
    }
    let all_true = make(DialectId::Zsh, AliasMode::GlobalAndSuffix, true);
    let all_false = make(DialectId::Fish, AliasMode::Disabled, false);
    assert_eq!(
        unpack_syntax_options(pack_syntax_options(all_true)),
        Ok(all_true)
    );
    assert_eq!(
        unpack_syntax_options(pack_syntax_options(all_false)),
        Ok(all_false)
    );
    assert_eq!(
        unpack_syntax_options([9, 0, 0, 0]),
        Err(CodecError::InvalidTag)
    );
    assert_eq!(
        unpack_syntax_options([0, 9, 0, 0]),
        Err(CodecError::InvalidTag)
    );
}
