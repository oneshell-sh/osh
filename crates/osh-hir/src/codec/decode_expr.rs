//! Binary decoder for `OSHC` word, parameter, glob, arithmetic, and conditional expressions.

use osh_core::ConcatMode;
use smallvec::SmallVec;

use crate::codec::CodecError;
use crate::codec::decode::Decoder;
use crate::word::{
    ArithAssignOp, ArithBinOp, ArithExpr, ArithUnaryOp, BraceExpr, CaseMode, CharClassItem,
    CmdSubstMode, CondExpr, ExtGlobKind, FishIndex, GlobPart, ParamExpand, ParamOp, ParamTarget,
    ProcSubstDir, ReplaceMode, SpecialParam, Subscript, TildePrefix, TrimSide, WordExpr, WordPart,
    ZshGlobQualifier, ZshModifier, ZshParamFlag,
};

impl Decoder<'_> {
    pub(super) fn read_word_expr(&mut self) -> Result<WordExpr, CodecError> {
        let len = self.read_var_usize()?;
        let mut parts = SmallVec::with_capacity(self.checked_count(len)?);
        for _ in 0..len {
            parts.push(self.read_word_part()?);
        }
        let concat_override = match self.read_u8()? {
            0 => None,
            1 => Some(ConcatMode::Splice),
            2 => Some(ConcatMode::Cartesian {
                empty_annihilates: false,
            }),
            3 => Some(ConcatMode::Cartesian {
                empty_annihilates: true,
            }),
            _ => return Err(CodecError::InvalidTag),
        };
        Ok(WordExpr {
            parts,
            concat_override,
        })
    }

    fn read_word_part(&mut self) -> Result<WordPart, CodecError> {
        match self.read_u8()? {
            0 => Ok(WordPart::Literal {
                bytes: self.read_small_bytes()?,
                quoted: self.read_bool()?,
            }),
            1 => {
                self.enter_depth()?;
                let len = self.read_var_usize()?;
                let mut inner = Vec::with_capacity(self.checked_count(len)?);
                for _ in 0..len {
                    inner.push(self.read_word_part()?);
                }
                self.exit_depth();
                Ok(WordPart::DoubleQuoted(inner))
            }
            2 => {
                let prefix = match self.read_u8()? {
                    0 => TildePrefix::Home,
                    1 => TildePrefix::User(self.read_small_bytes()?),
                    2 => TildePrefix::Pwd,
                    3 => TildePrefix::OldPwd,
                    4 => TildePrefix::DirStack {
                        offset: self.read_zigzag_i32()?,
                    },
                    5 => TildePrefix::NamedDir(self.read_sym()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(WordPart::Tilde(prefix))
            }
            3 => {
                let brace = match self.read_u8()? {
                    0 => BraceExpr::Alternation(self.read_words()?),
                    1 => BraceExpr::IntSeq {
                        start: self.read_zigzag_i64()?,
                        end: self.read_zigzag_i64()?,
                        step: self.read_opt_i64()?,
                        pad_width: self.read_u8()?,
                    },
                    2 => {
                        let start =
                            char::from_u32(self.read_var_u32()?).ok_or(CodecError::InvalidChar)?;
                        let end =
                            char::from_u32(self.read_var_u32()?).ok_or(CodecError::InvalidChar)?;
                        let step = self.read_opt_i64()?;
                        BraceExpr::CharSeq { start, end, step }
                    }
                    3 => BraceExpr::Ccl(self.read_word_id()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(WordPart::Brace(brace))
            }
            4 => Ok(WordPart::Param(Box::new(self.read_param_expand()?))),
            5 => {
                let body = self.read_stmt_id()?;
                let mode = match self.read_u8()? {
                    0 => CmdSubstMode::DollarParen,
                    1 => CmdSubstMode::Backtick,
                    2 => CmdSubstMode::NoFork,
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(WordPart::CmdSubst { body, mode })
            }
            6 => Ok(WordPart::Arith(self.read_arith_id()?)),
            7 => {
                let dir = match self.read_u8()? {
                    0 => ProcSubstDir::ReadFrom,
                    1 => ProcSubstDir::WriteTo,
                    2 => ProcSubstDir::TempFile,
                    _ => return Err(CodecError::InvalidTag),
                };
                let body = self.read_stmt_id()?;
                Ok(WordPart::ProcSubst { dir, body })
            }
            8 => Ok(WordPart::Glob(self.read_glob_part()?)),
            _ => Err(CodecError::InvalidTag),
        }
    }

    fn read_glob_part(&mut self) -> Result<GlobPart, CodecError> {
        match self.read_u8()? {
            0 => Ok(GlobPart::Star),
            1 => Ok(GlobPart::GlobStar),
            2 => Ok(GlobPart::GlobStarFollow),
            3 => Ok(GlobPart::Question),
            4 => {
                let negated = self.read_bool()?;
                let len = self.read_var_usize()?;
                let mut items = SmallVec::with_capacity(self.checked_count(len)?);
                for _ in 0..len {
                    items.push(match self.read_u8()? {
                        0 => CharClassItem::Byte(self.read_u8()?),
                        1 => CharClassItem::Range(self.read_u8()?, self.read_u8()?),
                        2 => CharClassItem::Named(self.read_small_bytes()?),
                        _ => return Err(CodecError::InvalidTag),
                    });
                }
                Ok(GlobPart::CharClass { negated, items })
            }
            5 => {
                let kind = match self.read_u8()? {
                    0 => ExtGlobKind::ZeroOrOne,
                    1 => ExtGlobKind::ZeroOrMore,
                    2 => ExtGlobKind::OneOrMore,
                    3 => ExtGlobKind::ExactlyOne,
                    4 => ExtGlobKind::Not,
                    _ => return Err(CodecError::InvalidTag),
                };
                let patterns = self.read_words()?;
                Ok(GlobPart::ExtGlob { kind, patterns })
            }
            6 => {
                let start = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_var_u64()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                let end = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_var_u64()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(GlobPart::ZshNumericRange { start, end })
            }
            7 => Ok(GlobPart::ZshNegate(self.read_word_id()?)),
            8 => Ok(GlobPart::ZshExclude {
                include: self.read_word_id()?,
                exclude: self.read_word_id()?,
            }),
            9 => Ok(GlobPart::ZshRepeat {
                pattern: self.read_word_id()?,
                one_or_more: self.read_bool()?,
            }),
            10 => {
                let len = self.read_var_usize()?;
                let mut quals = SmallVec::with_capacity(self.checked_count(len)?);
                for _ in 0..len {
                    quals.push(match self.read_u8()? {
                        0 => ZshGlobQualifier::PlainFile,
                        1 => ZshGlobQualifier::Directory,
                        2 => ZshGlobQualifier::Symlink,
                        3 => ZshGlobQualifier::Executable,
                        4 => ZshGlobQualifier::NullGlob,
                        5 => ZshGlobQualifier::DotGlob,
                        6 => ZshGlobQualifier::SortBy {
                            key: self.read_u8()?,
                            reverse: self.read_bool()?,
                        },
                        7 => {
                            let start = self.read_zigzag_i32()?;
                            let end = match self.read_u8()? {
                                0 => None,
                                1 => Some(self.read_zigzag_i32()?),
                                _ => return Err(CodecError::InvalidTag),
                            };
                            ZshGlobQualifier::Slice { start, end }
                        }
                        8 => ZshGlobQualifier::Raw(self.read_small_bytes()?),
                        _ => return Err(CodecError::InvalidTag),
                    });
                }
                Ok(GlobPart::ZshQualifiers(quals))
            }
            _ => Err(CodecError::InvalidTag),
        }
    }

    fn read_param_expand(&mut self) -> Result<ParamExpand, CodecError> {
        self.enter_depth()?;
        let target = match self.read_u8()? {
            0 => ParamTarget::Named(self.read_sym()?),
            1 => ParamTarget::Positional(self.read_var_u32()?),
            2 => {
                let sp = match self.read_u8()? {
                    0 => SpecialParam::AllAt,
                    1 => SpecialParam::AllStar,
                    2 => SpecialParam::ArgCount,
                    3 => SpecialParam::Status,
                    4 => SpecialParam::Flags,
                    5 => SpecialParam::Pid,
                    6 => SpecialParam::LastBgPid,
                    7 => SpecialParam::Arg0,
                    8 => SpecialParam::LastArg,
                    _ => return Err(CodecError::InvalidTag),
                };
                ParamTarget::Special(sp)
            }
            3 => ParamTarget::Nested(Box::new(self.read_param_expand()?)),
            _ => return Err(CodecError::InvalidTag),
        };
        let subscript = match self.read_u8()? {
            0 => None,
            1 => Some(self.read_subscript()?),
            _ => return Err(CodecError::InvalidTag),
        };
        let op = self.read_param_op()?;
        let f_len = self.read_var_usize()?;
        let mut zsh_flags = SmallVec::with_capacity(self.checked_count(f_len)?);
        for _ in 0..f_len {
            zsh_flags.push(self.read_zsh_param_flag()?);
        }
        let m_len = self.read_var_usize()?;
        let mut modifiers = SmallVec::with_capacity(self.checked_count(m_len)?);
        for _ in 0..m_len {
            modifiers.push(self.read_zsh_modifier()?);
        }
        let split_override = self.read_opt_bool()?;
        let glob_override = self.read_opt_bool()?;
        let rc_expand_override = self.read_opt_bool()?;
        let exists_test = self.read_bool()?;
        self.exit_depth();
        Ok(ParamExpand {
            target,
            subscript,
            op,
            zsh_flags,
            modifiers,
            split_override,
            glob_override,
            rc_expand_override,
            exists_test,
        })
    }

    fn read_subscript(&mut self) -> Result<Subscript, CodecError> {
        match self.read_u8()? {
            0 => Ok(Subscript::At),
            1 => Ok(Subscript::Star),
            2 => Ok(Subscript::Index(self.read_arith_id()?)),
            3 => Ok(Subscript::IndexOrKey {
                arith: self.read_arith_id()?,
                key: self.read_word_id()?,
            }),
            4 => Ok(Subscript::Slice {
                start: self.read_arith_id()?,
                end: self.read_opt_arith_id()?,
                raw_key: self.read_opt_word_id()?,
            }),
            5 => Ok(Subscript::Key(self.read_word_id()?)),
            6 => {
                let len = self.read_var_usize()?;
                let mut indices = SmallVec::with_capacity(self.checked_count(len)?);
                for _ in 0..len {
                    indices.push(match self.read_u8()? {
                        0 => FishIndex::Single(self.read_arith_id()?),
                        1 => FishIndex::Range {
                            start: self.read_opt_arith_id()?,
                            end: self.read_opt_arith_id()?,
                        },
                        _ => return Err(CodecError::InvalidTag),
                    });
                }
                Ok(Subscript::Fish(indices))
            }
            _ => Err(CodecError::InvalidTag),
        }
    }

    fn read_param_op(&mut self) -> Result<ParamOp, CodecError> {
        match self.read_u8()? {
            0 => Ok(ParamOp::None),
            1 => Ok(ParamOp::Length),
            2 => Ok(ParamOp::Keys {
                splice: self.read_bool()?,
            }),
            3 => Ok(ParamOp::Indirect),
            4 => Ok(ParamOp::Default {
                colon_null: self.read_bool()?,
                word: self.read_word_id()?,
            }),
            5 => Ok(ParamOp::AssignDefault {
                colon_null: self.read_bool()?,
                word: self.read_word_id()?,
            }),
            6 => Ok(ParamOp::ErrorIfUnset {
                colon_null: self.read_bool()?,
                msg: self.read_opt_word_id()?,
            }),
            7 => Ok(ParamOp::Alternate {
                colon_null: self.read_bool()?,
                word: self.read_word_id()?,
            }),
            8 => {
                let side = match self.read_u8()? {
                    0 => TrimSide::Prefix,
                    1 => TrimSide::Suffix,
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(ParamOp::Trim {
                    side,
                    longest: self.read_bool()?,
                    pattern: self.read_word_id()?,
                })
            }
            9 => {
                let mode = match self.read_u8()? {
                    0 => ReplaceMode::First,
                    1 => ReplaceMode::All,
                    2 => ReplaceMode::Prefix,
                    3 => ReplaceMode::Suffix,
                    4 => ReplaceMode::Whole,
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(ParamOp::Replace {
                    mode,
                    pattern: self.read_word_id()?,
                    replacement: self.read_word_id()?,
                })
            }
            10 => {
                let mode = match self.read_u8()? {
                    0 => CaseMode::UpperFirst,
                    1 => CaseMode::UpperAll,
                    2 => CaseMode::LowerFirst,
                    3 => CaseMode::LowerAll,
                    4 => CaseMode::ToggleFirst,
                    5 => CaseMode::ToggleAll,
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(ParamOp::CaseMod {
                    mode,
                    pattern: self.read_opt_word_id()?,
                })
            }
            11 => Ok(ParamOp::BadSubst(self.read_small_bytes()?)),
            _ => Err(CodecError::InvalidTag),
        }
    }

    fn read_zsh_param_flag(&mut self) -> Result<ZshParamFlag, CodecError> {
        match self.read_u8()? {
            0 => Ok(ZshParamFlag::SplitLines),
            1 => Ok(ZshParamFlag::SplitOn(self.read_small_bytes()?)),
            2 => Ok(ZshParamFlag::JoinWith(self.read_small_bytes()?)),
            3 => Ok(ZshParamFlag::Upper),
            4 => Ok(ZshParamFlag::Lower),
            5 => Ok(ZshParamFlag::Capitalize),
            6 => Ok(ZshParamFlag::Keys),
            7 => Ok(ZshParamFlag::Values),
            8 => Ok(ZshParamFlag::Unique),
            9 => Ok(ZshParamFlag::SortAsc),
            10 => Ok(ZshParamFlag::SortDesc),
            11 => Ok(ZshParamFlag::Quote),
            12 => Ok(ZshParamFlag::SplitWords),
            13 => Ok(ZshParamFlag::SplitWordsZ(self.read_small_bytes()?)),
            14 => Ok(ZshParamFlag::EvalParam),
            15 => Ok(ZshParamFlag::Raw(self.read_small_bytes()?)),
            _ => Err(CodecError::InvalidTag),
        }
    }

    fn read_zsh_modifier(&mut self) -> Result<ZshModifier, CodecError> {
        self.enter_depth()?;
        let res = match self.read_u8()? {
            0 => Ok(ZshModifier::Head),
            1 => Ok(ZshModifier::HeadCount(self.read_var_u32()?)),
            2 => Ok(ZshModifier::Tail),
            3 => Ok(ZshModifier::TailCount(self.read_var_u32()?)),
            4 => Ok(ZshModifier::Root),
            5 => Ok(ZshModifier::Extension),
            6 => Ok(ZshModifier::Absolute),
            7 => Ok(ZshModifier::Realpath),
            8 => Ok(ZshModifier::Physical),
            9 => Ok(ZshModifier::Upper),
            10 => Ok(ZshModifier::Lower),
            11 => Ok(ZshModifier::Quote),
            12 => Ok(ZshModifier::Unquote),
            13 => {
                let max = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_var_u32()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                let inner = Box::new(self.read_zsh_modifier()?);
                Ok(ZshModifier::Repeat { max, inner })
            }
            14 => Ok(ZshModifier::Substitute {
                pattern: self.read_word_id()?,
                replacement: self.read_word_id()?,
                global: self.read_bool()?,
            }),
            _ => Err(CodecError::InvalidTag),
        };
        self.exit_depth();
        res
    }

    pub(super) fn read_arith_expr(&mut self) -> Result<ArithExpr, CodecError> {
        match self.read_u8()? {
            0 => Ok(ArithExpr::Int(self.read_zigzag_i64()?)),
            1 => Ok(ArithExpr::Float(f64::from_bits(self.read_u64_le()?))),
            2 => Ok(ArithExpr::Var(self.read_sym()?)),
            3 => Ok(ArithExpr::Subscript {
                var: self.read_sym()?,
                index: self.read_arith_id()?,
            }),
            4 => Ok(ArithExpr::Word(self.read_word_id()?)),
            5 => {
                let op = match self.read_u8()? {
                    0 => ArithUnaryOp::Plus,
                    1 => ArithUnaryOp::Neg,
                    2 => ArithUnaryOp::BitNot,
                    3 => ArithUnaryOp::LogNot,
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(ArithExpr::Unary {
                    op,
                    expr: self.read_arith_id()?,
                })
            }
            6 => {
                let op = match self.read_u8()? {
                    0 => ArithBinOp::Add,
                    1 => ArithBinOp::Sub,
                    2 => ArithBinOp::Mul,
                    3 => ArithBinOp::Div,
                    4 => ArithBinOp::Rem,
                    5 => ArithBinOp::Pow,
                    6 => ArithBinOp::Shl,
                    7 => ArithBinOp::Shr,
                    8 => ArithBinOp::BitAnd,
                    9 => ArithBinOp::BitXor,
                    10 => ArithBinOp::BitOr,
                    11 => ArithBinOp::Eq,
                    12 => ArithBinOp::Ne,
                    13 => ArithBinOp::Lt,
                    14 => ArithBinOp::Le,
                    15 => ArithBinOp::Gt,
                    16 => ArithBinOp::Ge,
                    17 => ArithBinOp::LogAnd,
                    18 => ArithBinOp::LogOr,
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(ArithExpr::Binary {
                    op,
                    lhs: self.read_arith_id()?,
                    rhs: self.read_arith_id()?,
                })
            }
            7 => {
                let op = match self.read_u8()? {
                    0 => ArithAssignOp::Assign,
                    1 => ArithAssignOp::AddAssign,
                    2 => ArithAssignOp::SubAssign,
                    3 => ArithAssignOp::MulAssign,
                    4 => ArithAssignOp::DivAssign,
                    5 => ArithAssignOp::RemAssign,
                    6 => ArithAssignOp::ShlAssign,
                    7 => ArithAssignOp::ShrAssign,
                    8 => ArithAssignOp::BitAndAssign,
                    9 => ArithAssignOp::BitXorAssign,
                    10 => ArithAssignOp::BitOrAssign,
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(ArithExpr::Assign {
                    op,
                    target: self.read_sym()?,
                    index: self.read_opt_arith_id()?,
                    value: self.read_arith_id()?,
                })
            }
            8 => Ok(ArithExpr::Ternary {
                cond: self.read_arith_id()?,
                then_expr: self.read_arith_id()?,
                else_expr: self.read_arith_id()?,
            }),
            9 => Ok(ArithExpr::Comma {
                lhs: self.read_arith_id()?,
                rhs: self.read_arith_id()?,
            }),
            10 => Ok(ArithExpr::PreInc {
                var: self.read_sym()?,
                index: self.read_opt_arith_id()?,
            }),
            11 => Ok(ArithExpr::PreDec {
                var: self.read_sym()?,
                index: self.read_opt_arith_id()?,
            }),
            12 => Ok(ArithExpr::PostInc {
                var: self.read_sym()?,
                index: self.read_opt_arith_id()?,
            }),
            13 => Ok(ArithExpr::PostDec {
                var: self.read_sym()?,
                index: self.read_opt_arith_id()?,
            }),
            14 => {
                let name = self.read_sym()?;
                let len = self.read_var_usize()?;
                let mut args = SmallVec::with_capacity(self.checked_count(len)?);
                for _ in 0..len {
                    args.push(self.read_arith_id()?);
                }
                let raw_args = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_small_bytes()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                Ok(ArithExpr::Call {
                    name,
                    args,
                    raw_args,
                })
            }
            15 => Ok(ArithExpr::CharCode(self.read_sym()?)),
            16 => Ok(ArithExpr::LeadingZeroInt(self.read_small_bytes()?)),
            17 => {
                let base = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_u8()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                let no_radix = self.read_bool()?;
                let sep_group = match self.read_u8()? {
                    0 => None,
                    1 => Some(self.read_u8()?),
                    _ => return Err(CodecError::InvalidTag),
                };
                let expr = self.read_arith_id()?;
                Ok(ArithExpr::Format {
                    base,
                    no_radix,
                    sep_group,
                    expr,
                })
            }
            18 => Ok(ArithExpr::Error(self.read_small_bytes()?)),
            19 => Ok(ArithExpr::Dynamic(self.read_word_id()?)),
            _ => Err(CodecError::InvalidTag),
        }
    }

    pub(super) fn read_cond_expr(&mut self) -> Result<CondExpr, CodecError> {
        match self.read_u8()? {
            0 => Ok(CondExpr::WordNonEmpty(self.read_word_id()?)),
            1 => Ok(CondExpr::Unary {
                op: self.read_small_bytes()?,
                arg: self.read_word_id()?,
            }),
            2 => Ok(CondExpr::Binary {
                op: self.read_small_bytes()?,
                lhs: self.read_word_id()?,
                rhs: self.read_word_id()?,
            }),
            3 => Ok(CondExpr::Not(self.read_cond_id()?)),
            4 => Ok(CondExpr::And(self.read_cond_id()?, self.read_cond_id()?)),
            5 => Ok(CondExpr::Or(self.read_cond_id()?, self.read_cond_id()?)),
            _ => Err(CodecError::InvalidTag),
        }
    }
}
