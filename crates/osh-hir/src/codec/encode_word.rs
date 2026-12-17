//! Binary encoder for word, glob, and parameter expansion expressions.

use osh_core::ConcatMode;

use crate::codec::encode::Encoder;
use crate::word::{
    BraceExpr, CaseMode, CharClassItem, CmdSubstMode, ExtGlobKind, FishIndex, GlobPart,
    ParamExpand, ParamOp, ParamTarget, ProcSubstDir, ReplaceMode, SpecialParam, Subscript,
    TildePrefix, TrimSide, WordExpr, WordPart, ZshGlobQualifier, ZshModifier, ZshParamFlag,
};

impl Encoder {
    pub(super) fn write_word_expr(&mut self, word: &WordExpr) {
        let WordExpr {
            parts,
            concat_override,
        } = word;
        self.write_var_usize(parts.len());
        for part in parts {
            self.write_word_part(part);
        }
        match concat_override {
            None => self.write_u8(0),
            Some(ConcatMode::Splice) => self.write_u8(1),
            Some(ConcatMode::Cartesian {
                empty_annihilates: false,
            }) => self.write_u8(2),
            Some(ConcatMode::Cartesian {
                empty_annihilates: true,
            }) => self.write_u8(3),
        }
    }

    fn write_word_part(&mut self, part: &WordPart) {
        match part {
            WordPart::Literal { bytes, quoted } => {
                self.write_u8(0);
                self.write_small_bytes(bytes);
                self.write_bool(*quoted);
            }
            WordPart::DoubleQuoted(inner) => {
                self.write_u8(1);
                self.write_var_usize(inner.len());
                for p in inner {
                    self.write_word_part(p);
                }
            }
            WordPart::Tilde(prefix) => {
                self.write_u8(2);
                match prefix {
                    TildePrefix::Home => self.write_u8(0),
                    TildePrefix::User(u) => {
                        self.write_u8(1);
                        self.write_small_bytes(u);
                    }
                    TildePrefix::Pwd => self.write_u8(2),
                    TildePrefix::OldPwd => self.write_u8(3),
                    TildePrefix::DirStack { offset } => {
                        self.write_u8(4);
                        self.write_zigzag_i32(*offset);
                    }
                    TildePrefix::NamedDir(sym) => {
                        self.write_u8(5);
                        self.write_sym(*sym);
                    }
                }
            }
            WordPart::Brace(brace) => {
                self.write_u8(3);
                match brace {
                    BraceExpr::Alternation(ws) => {
                        self.write_u8(0);
                        self.write_words(ws);
                    }
                    BraceExpr::IntSeq {
                        start,
                        end,
                        step,
                        pad_width,
                    } => {
                        self.write_u8(1);
                        self.write_zigzag_i64(*start);
                        self.write_zigzag_i64(*end);
                        self.write_opt_i64(*step);
                        self.write_u8(*pad_width);
                    }
                    BraceExpr::CharSeq { start, end, step } => {
                        self.write_u8(2);
                        self.write_var_u32(*start as u32);
                        self.write_var_u32(*end as u32);
                        self.write_opt_i64(*step);
                    }
                    BraceExpr::Ccl(w) => {
                        self.write_u8(3);
                        self.write_word_id(*w);
                    }
                }
            }
            WordPart::Param(param) => {
                self.write_u8(4);
                self.write_param_expand(param);
            }
            WordPart::CmdSubst { body, mode } => {
                self.write_u8(5);
                self.write_stmt_id(*body);
                self.write_u8(match mode {
                    CmdSubstMode::DollarParen => 0,
                    CmdSubstMode::Backtick => 1,
                    CmdSubstMode::NoFork => 2,
                });
            }
            WordPart::Arith(a) => {
                self.write_u8(6);
                self.write_arith_id(*a);
            }
            WordPart::ProcSubst { dir, body } => {
                self.write_u8(7);
                self.write_u8(match dir {
                    ProcSubstDir::ReadFrom => 0,
                    ProcSubstDir::WriteTo => 1,
                    ProcSubstDir::TempFile => 2,
                });
                self.write_stmt_id(*body);
            }
            WordPart::Glob(glob) => {
                self.write_u8(8);
                self.write_glob_part(glob);
            }
        }
    }

    fn write_opt_i64(&mut self, v: Option<i64>) {
        match v {
            None => self.write_u8(0),
            Some(n) => {
                self.write_u8(1);
                self.write_zigzag_i64(n);
            }
        }
    }

    fn write_glob_part(&mut self, glob: &GlobPart) {
        match glob {
            GlobPart::Star => self.write_u8(0),
            GlobPart::GlobStar => self.write_u8(1),
            GlobPart::GlobStarFollow => self.write_u8(2),
            GlobPart::Question => self.write_u8(3),
            GlobPart::CharClass { negated, items } => {
                self.write_u8(4);
                self.write_bool(*negated);
                self.write_var_usize(items.len());
                for item in items {
                    match item {
                        CharClassItem::Byte(b) => {
                            self.write_u8(0);
                            self.write_u8(*b);
                        }
                        CharClassItem::Range(a, b) => {
                            self.write_u8(1);
                            self.write_u8(*a);
                            self.write_u8(*b);
                        }
                        CharClassItem::Named(name) => {
                            self.write_u8(2);
                            self.write_small_bytes(name);
                        }
                    }
                }
            }
            GlobPart::ExtGlob { kind, patterns } => {
                self.write_u8(5);
                self.write_u8(match kind {
                    ExtGlobKind::ZeroOrOne => 0,
                    ExtGlobKind::ZeroOrMore => 1,
                    ExtGlobKind::OneOrMore => 2,
                    ExtGlobKind::ExactlyOne => 3,
                    ExtGlobKind::Not => 4,
                });
                self.write_words(patterns);
            }
            GlobPart::ZshNumericRange { start, end } => {
                self.write_u8(6);
                match start {
                    None => self.write_u8(0),
                    Some(v) => {
                        self.write_u8(1);
                        self.write_var_u64(*v);
                    }
                }
                match end {
                    None => self.write_u8(0),
                    Some(v) => {
                        self.write_u8(1);
                        self.write_var_u64(*v);
                    }
                }
            }
            GlobPart::ZshNegate(w) => {
                self.write_u8(7);
                self.write_word_id(*w);
            }
            GlobPart::ZshExclude { include, exclude } => {
                self.write_u8(8);
                self.write_word_id(*include);
                self.write_word_id(*exclude);
            }
            GlobPart::ZshRepeat {
                pattern,
                one_or_more,
            } => {
                self.write_u8(9);
                self.write_word_id(*pattern);
                self.write_bool(*one_or_more);
            }
            GlobPart::ZshQualifiers(quals) => {
                self.write_u8(10);
                self.write_var_usize(quals.len());
                for q in quals {
                    match q {
                        ZshGlobQualifier::PlainFile => self.write_u8(0),
                        ZshGlobQualifier::Directory => self.write_u8(1),
                        ZshGlobQualifier::Symlink => self.write_u8(2),
                        ZshGlobQualifier::Executable => self.write_u8(3),
                        ZshGlobQualifier::NullGlob => self.write_u8(4),
                        ZshGlobQualifier::DotGlob => self.write_u8(5),
                        ZshGlobQualifier::SortBy { key, reverse } => {
                            self.write_u8(6);
                            self.write_u8(*key);
                            self.write_bool(*reverse);
                        }
                        ZshGlobQualifier::Slice { start, end } => {
                            self.write_u8(7);
                            self.write_zigzag_i32(*start);
                            match end {
                                None => self.write_u8(0),
                                Some(e) => {
                                    self.write_u8(1);
                                    self.write_zigzag_i32(*e);
                                }
                            }
                        }
                        ZshGlobQualifier::Raw(raw) => {
                            self.write_u8(8);
                            self.write_small_bytes(raw);
                        }
                    }
                }
            }
        }
    }

    fn write_param_expand(&mut self, param: &ParamExpand) {
        let ParamExpand {
            target,
            subscript,
            op,
            zsh_flags,
            modifiers,
            split_override,
            glob_override,
            rc_expand_override,
            exists_test,
        } = param;
        match target {
            ParamTarget::Named(sym) => {
                self.write_u8(0);
                self.write_sym(*sym);
            }
            ParamTarget::Positional(n) => {
                self.write_u8(1);
                self.write_var_u32(*n);
            }
            ParamTarget::Special(sp) => {
                self.write_u8(2);
                self.write_u8(match sp {
                    SpecialParam::AllAt => 0,
                    SpecialParam::AllStar => 1,
                    SpecialParam::ArgCount => 2,
                    SpecialParam::Status => 3,
                    SpecialParam::Flags => 4,
                    SpecialParam::Pid => 5,
                    SpecialParam::LastBgPid => 6,
                    SpecialParam::Arg0 => 7,
                    SpecialParam::LastArg => 8,
                });
            }
            ParamTarget::Nested(inner) => {
                self.write_u8(3);
                self.write_param_expand(inner);
            }
        }
        match subscript {
            None => self.write_u8(0),
            Some(sub) => {
                self.write_u8(1);
                self.write_subscript(sub);
            }
        }
        self.write_param_op(op);
        self.write_var_usize(zsh_flags.len());
        for flag in zsh_flags {
            self.write_zsh_param_flag(flag);
        }
        self.write_var_usize(modifiers.len());
        for m in modifiers {
            self.write_zsh_modifier(m);
        }
        self.write_opt_bool(*split_override);
        self.write_opt_bool(*glob_override);
        self.write_opt_bool(*rc_expand_override);
        self.write_bool(*exists_test);
    }

    fn write_subscript(&mut self, sub: &Subscript) {
        match sub {
            Subscript::At => self.write_u8(0),
            Subscript::Star => self.write_u8(1),
            Subscript::Index(a) => {
                self.write_u8(2);
                self.write_arith_id(*a);
            }
            Subscript::IndexOrKey { arith, key } => {
                self.write_u8(3);
                self.write_arith_id(*arith);
                self.write_word_id(*key);
            }
            Subscript::Slice {
                start,
                end,
                raw_key,
            } => {
                self.write_u8(4);
                self.write_arith_id(*start);
                self.write_opt_arith_id(*end);
                self.write_opt_word_id(*raw_key);
            }
            Subscript::Key(w) => {
                self.write_u8(5);
                self.write_word_id(*w);
            }
            Subscript::Fish(indices) => {
                self.write_u8(6);
                self.write_var_usize(indices.len());
                for idx in indices {
                    match idx {
                        FishIndex::Single(a) => {
                            self.write_u8(0);
                            self.write_arith_id(*a);
                        }
                        FishIndex::Range { start, end } => {
                            self.write_u8(1);
                            self.write_opt_arith_id(*start);
                            self.write_opt_arith_id(*end);
                        }
                    }
                }
            }
        }
    }

    fn write_param_op(&mut self, op: &ParamOp) {
        match op {
            ParamOp::None => self.write_u8(0),
            ParamOp::Length => self.write_u8(1),
            ParamOp::Keys { splice } => {
                self.write_u8(2);
                self.write_bool(*splice);
            }
            ParamOp::Indirect => self.write_u8(3),
            ParamOp::Default { colon_null, word } => {
                self.write_u8(4);
                self.write_bool(*colon_null);
                self.write_word_id(*word);
            }
            ParamOp::AssignDefault { colon_null, word } => {
                self.write_u8(5);
                self.write_bool(*colon_null);
                self.write_word_id(*word);
            }
            ParamOp::ErrorIfUnset { colon_null, msg } => {
                self.write_u8(6);
                self.write_bool(*colon_null);
                self.write_opt_word_id(*msg);
            }
            ParamOp::Alternate { colon_null, word } => {
                self.write_u8(7);
                self.write_bool(*colon_null);
                self.write_word_id(*word);
            }
            ParamOp::Trim {
                side,
                longest,
                pattern,
            } => {
                self.write_u8(8);
                self.write_u8(match side {
                    TrimSide::Prefix => 0,
                    TrimSide::Suffix => 1,
                });
                self.write_bool(*longest);
                self.write_word_id(*pattern);
            }
            ParamOp::Replace {
                mode,
                pattern,
                replacement,
            } => {
                self.write_u8(9);
                self.write_u8(match mode {
                    ReplaceMode::First => 0,
                    ReplaceMode::All => 1,
                    ReplaceMode::Prefix => 2,
                    ReplaceMode::Suffix => 3,
                    ReplaceMode::Whole => 4,
                });
                self.write_word_id(*pattern);
                self.write_word_id(*replacement);
            }
            ParamOp::CaseMod { mode, pattern } => {
                self.write_u8(10);
                self.write_u8(match mode {
                    CaseMode::UpperFirst => 0,
                    CaseMode::UpperAll => 1,
                    CaseMode::LowerFirst => 2,
                    CaseMode::LowerAll => 3,
                    CaseMode::ToggleFirst => 4,
                    CaseMode::ToggleAll => 5,
                });
                self.write_opt_word_id(*pattern);
            }
            ParamOp::BadSubst(msg) => {
                self.write_u8(11);
                self.write_small_bytes(msg);
            }
        }
    }

    fn write_zsh_param_flag(&mut self, flag: &ZshParamFlag) {
        match flag {
            ZshParamFlag::SplitLines => self.write_u8(0),
            ZshParamFlag::SplitOn(b) => {
                self.write_u8(1);
                self.write_small_bytes(b);
            }
            ZshParamFlag::JoinWith(b) => {
                self.write_u8(2);
                self.write_small_bytes(b);
            }
            ZshParamFlag::Upper => self.write_u8(3),
            ZshParamFlag::Lower => self.write_u8(4),
            ZshParamFlag::Capitalize => self.write_u8(5),
            ZshParamFlag::Keys => self.write_u8(6),
            ZshParamFlag::Values => self.write_u8(7),
            ZshParamFlag::Unique => self.write_u8(8),
            ZshParamFlag::SortAsc => self.write_u8(9),
            ZshParamFlag::SortDesc => self.write_u8(10),
            ZshParamFlag::Quote => self.write_u8(11),
            ZshParamFlag::SplitWords => self.write_u8(12),
            ZshParamFlag::SplitWordsZ(b) => {
                self.write_u8(13);
                self.write_small_bytes(b);
            }
            ZshParamFlag::EvalParam => self.write_u8(14),
            ZshParamFlag::Raw(b) => {
                self.write_u8(15);
                self.write_small_bytes(b);
            }
        }
    }

    fn write_zsh_modifier(&mut self, m: &ZshModifier) {
        match m {
            ZshModifier::Head => self.write_u8(0),
            ZshModifier::HeadCount(n) => {
                self.write_u8(1);
                self.write_var_u32(*n);
            }
            ZshModifier::Tail => self.write_u8(2),
            ZshModifier::TailCount(n) => {
                self.write_u8(3);
                self.write_var_u32(*n);
            }
            ZshModifier::Root => self.write_u8(4),
            ZshModifier::Extension => self.write_u8(5),
            ZshModifier::Absolute => self.write_u8(6),
            ZshModifier::Realpath => self.write_u8(7),
            ZshModifier::Physical => self.write_u8(8),
            ZshModifier::Upper => self.write_u8(9),
            ZshModifier::Lower => self.write_u8(10),
            ZshModifier::Quote => self.write_u8(11),
            ZshModifier::Unquote => self.write_u8(12),
            ZshModifier::Repeat { max, inner } => {
                self.write_u8(13);
                match max {
                    None => self.write_u8(0),
                    Some(n) => {
                        self.write_u8(1);
                        self.write_var_u32(*n);
                    }
                }
                self.write_zsh_modifier(inner);
            }
            ZshModifier::Substitute {
                pattern,
                replacement,
                global,
            } => {
                self.write_u8(14);
                self.write_word_id(*pattern);
                self.write_word_id(*replacement);
                self.write_bool(*global);
            }
        }
    }
}
