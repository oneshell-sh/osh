use std::fmt::Write as _;

use crate::ids::{ArithId, CondId, WordId};
use crate::word::{
    ArithExpr, BraceExpr, CondExpr, FishIndex, GlobPart, ParamExpand, ParamOp, ParamTarget,
    Subscript, TildePrefix, WordPart, ZshModifier,
};

use super::Printer;

impl Printer<'_> {
    pub(super) fn word(&mut self, id: WordId) {
        let idx = id.index();
        let Some((word, _)) = self.unit.words.get(idx) else {
            let _ = write!(self.out, "<invalid-{id}>");
            return;
        };
        if self.active_words[idx] {
            let _ = write!(self.out, "<cycle-{id}>");
            return;
        }
        self.active_words[idx] = true;

        self.out.push_str("(word");
        if let Some(mode) = word.concat_override {
            let _ = write!(self.out, " :concat {mode:?}");
        }
        for part in &word.parts {
            self.out.push(' ');
            self.word_part(part);
        }
        self.out.push(')');
        self.active_words[idx] = false;
    }

    fn word_part(&mut self, part: &WordPart) {
        match part {
            WordPart::Literal { bytes, quoted } => {
                self.out.push_str(if *quoted { "(qlit " } else { "(lit " });
                self.bytes(bytes.as_bytes());
                self.out.push(')');
            }
            WordPart::DoubleQuoted(parts) => {
                self.out.push_str("(dquote");
                for p in parts {
                    self.out.push(' ');
                    self.word_part(p);
                }
                self.out.push(')');
            }
            WordPart::Tilde(t) => {
                self.out.push_str("(tilde ");
                match t {
                    TildePrefix::Home => self.out.push_str("home"),
                    TildePrefix::User(u) => self.bytes(u.as_bytes()),
                    TildePrefix::Pwd => self.out.push_str("pwd"),
                    TildePrefix::OldPwd => self.out.push_str("oldpwd"),
                    TildePrefix::DirStack { offset } => {
                        let _ = write!(self.out, "stack:{offset}");
                    }
                    TildePrefix::NamedDir(sym) => self.sym(*sym),
                }
                self.out.push(')');
            }
            WordPart::Brace(brace) => {
                self.out.push_str("(brace ");
                match brace {
                    BraceExpr::Alternation(words) => self.word_group(words),
                    BraceExpr::IntSeq {
                        start,
                        end,
                        step,
                        pad_width,
                    } => {
                        let _ =
                            write!(self.out, "int {start}..{end} step={step:?} pad={pad_width}");
                    }
                    BraceExpr::CharSeq { start, end, step } => {
                        let _ = write!(self.out, "char {start}..{end} step={step:?}");
                    }
                    BraceExpr::Ccl(w) => {
                        self.out.push_str("ccl ");
                        self.word(*w);
                    }
                }
                self.out.push(')');
            }
            WordPart::Param(param) => self.param(param),
            WordPart::CmdSubst { body, mode } => {
                let _ = write!(self.out, "(cmd-subst {mode:?} ");
                self.stmt(*body);
                self.out.push(')');
            }
            WordPart::Arith(id) => {
                self.out.push_str("(arith ");
                self.arith(*id);
                self.out.push(')');
            }
            WordPart::ProcSubst { dir, body } => {
                let _ = write!(self.out, "(proc-subst {dir:?} ");
                self.stmt(*body);
                self.out.push(')');
            }
            WordPart::Glob(glob) => self.glob(glob),
        }
    }

    fn glob(&mut self, glob: &GlobPart) {
        match glob {
            GlobPart::Star => self.out.push_str("(glob *)"),
            GlobPart::GlobStar => self.out.push_str("(glob **)"),
            GlobPart::GlobStarFollow => self.out.push_str("(glob ***)"),
            GlobPart::Question => self.out.push_str("(glob ?)"),
            GlobPart::ExtGlob { kind, patterns } => {
                let _ = write!(self.out, "(glob ext {kind:?} ");
                self.word_group(patterns);
                self.out.push(')');
            }
            GlobPart::ZshNegate(w) => {
                self.out.push_str("(glob neg ");
                self.word(*w);
                self.out.push(')');
            }
            GlobPart::ZshExclude { include, exclude } => {
                self.out.push_str("(glob excl ");
                self.word(*include);
                self.out.push(' ');
                self.word(*exclude);
                self.out.push(')');
            }
            GlobPart::ZshRepeat {
                pattern,
                one_or_more,
            } => {
                let _ = write!(self.out, "(glob repeat(plus={one_or_more}) ");
                self.word(*pattern);
                self.out.push(')');
            }
            other => {
                let _ = write!(self.out, "(glob {other:?})");
            }
        }
    }

    fn param(&mut self, param: &ParamExpand) {
        self.out.push_str("(param ");
        match &param.target {
            ParamTarget::Named(sym) => self.sym(*sym),
            ParamTarget::Positional(n) => {
                let _ = write!(self.out, "${n}");
            }
            ParamTarget::Special(sp) => {
                let _ = write!(self.out, "{sp:?}");
            }
            ParamTarget::Nested(inner) => self.param(inner),
        }
        if let Some(sub) = &param.subscript {
            self.out.push_str(" [");
            match sub {
                Subscript::At => self.out.push('@'),
                Subscript::Star => self.out.push('*'),
                Subscript::Index(id) => self.arith(*id),
                Subscript::IndexOrKey { arith, .. } => self.arith(*arith),
                Subscript::Slice { start, end, .. } => {
                    self.arith(*start);
                    self.out.push(',');
                    self.opt_arith(*end);
                }
                Subscript::Key(w) => self.word(*w),
                Subscript::Fish(items) => {
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            self.out.push(' ');
                        }
                        match item {
                            FishIndex::Single(id) => self.arith(*id),
                            FishIndex::Range { start, end } => {
                                self.opt_arith(*start);
                                self.out.push_str("..");
                                self.opt_arith(*end);
                            }
                        }
                    }
                }
            }
            self.out.push(']');
        }
        self.param_op(&param.op);
        if !param.zsh_flags.is_empty() {
            let _ = write!(self.out, " :flags {:?}", param.zsh_flags);
        }
        if !param.modifiers.is_empty() {
            self.out.push_str(" :mods (");
            for (i, m) in param.modifiers.iter().enumerate() {
                if i > 0 {
                    self.out.push(' ');
                }
                match m {
                    ZshModifier::Substitute {
                        pattern,
                        replacement,
                        global,
                    } => {
                        let _ = write!(self.out, "(sub global={global} ");
                        self.word(*pattern);
                        self.out.push(' ');
                        self.word(*replacement);
                        self.out.push(')');
                    }
                    other => {
                        let _ = write!(self.out, "{other:?}");
                    }
                }
            }
            self.out.push(')');
        }
        if param.exists_test {
            self.out.push_str(" :exists");
        }
        self.out.push(')');
    }

    fn param_op(&mut self, op: &ParamOp) {
        match op {
            ParamOp::None => {}
            ParamOp::Length => self.out.push_str(" :len"),
            ParamOp::Keys { splice } => {
                let _ = write!(self.out, " :keys(splice={splice})");
            }
            ParamOp::Indirect => self.out.push_str(" :indirect"),
            ParamOp::Default { colon_null, word } => {
                let _ = write!(self.out, " :default(colon={colon_null}) ");
                self.word(*word);
            }
            ParamOp::AssignDefault { colon_null, word } => {
                let _ = write!(self.out, " :assign-default(colon={colon_null}) ");
                self.word(*word);
            }
            ParamOp::ErrorIfUnset { colon_null, msg } => {
                let _ = write!(self.out, " :err-unset(colon={colon_null})");
                if let Some(w) = msg {
                    self.out.push(' ');
                    self.word(*w);
                }
            }
            ParamOp::Alternate { colon_null, word } => {
                let _ = write!(self.out, " :alt(colon={colon_null}) ");
                self.word(*word);
            }
            ParamOp::Trim {
                side,
                longest,
                pattern,
            } => {
                let _ = write!(self.out, " :trim({side},longest={longest}) ");
                self.word(*pattern);
            }
            ParamOp::Replace {
                mode,
                pattern,
                replacement,
            } => {
                let _ = write!(self.out, " :replace({mode:?}) ");
                self.word(*pattern);
                self.out.push(' ');
                self.word(*replacement);
            }
            ParamOp::CaseMod { mode, pattern } => {
                let _ = write!(self.out, " :case({mode:?})");
                if let Some(w) = pattern {
                    self.out.push(' ');
                    self.word(*w);
                }
            }
            ParamOp::BadSubst(msg) => {
                let _ = write!(self.out, " :bad-subst({:?})", msg.as_bytes());
            }
        }
    }

    pub(super) fn arith(&mut self, id: ArithId) {
        let idx = id.index();
        let Some((expr, _)) = self.unit.ariths.get(idx) else {
            let _ = write!(self.out, "<invalid-{id}>");
            return;
        };
        if self.active_ariths[idx] {
            let _ = write!(self.out, "<cycle-{id}>");
            return;
        }
        self.active_ariths[idx] = true;

        match expr {
            ArithExpr::Int(n) => {
                let _ = write!(self.out, "{n}");
            }
            ArithExpr::Float(v) => {
                let _ = write!(self.out, "{v}");
            }
            ArithExpr::Var(sym) => self.sym(*sym),
            ArithExpr::Subscript { var, index } => {
                self.out.push_str("(aref ");
                self.sym(*var);
                self.out.push(' ');
                self.arith(*index);
                self.out.push(')');
            }
            ArithExpr::Word(w) => self.word(*w),
            ArithExpr::Unary { op, expr } => {
                let _ = write!(self.out, "({op:?} ");
                self.arith(*expr);
                self.out.push(')');
            }
            ArithExpr::Binary { op, lhs, rhs } => {
                let _ = write!(self.out, "({op:?} ");
                self.arith(*lhs);
                self.out.push(' ');
                self.arith(*rhs);
                self.out.push(')');
            }
            ArithExpr::Assign {
                op,
                target,
                index,
                value,
            } => {
                let _ = write!(self.out, "({op:?} ");
                self.sym(*target);
                if let Some(i) = index {
                    self.out.push('[');
                    self.arith(*i);
                    self.out.push(']');
                }
                self.out.push(' ');
                self.arith(*value);
                self.out.push(')');
            }
            ArithExpr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                self.out.push_str("(?: ");
                self.arith(*cond);
                self.out.push(' ');
                self.arith(*then_expr);
                self.out.push(' ');
                self.arith(*else_expr);
                self.out.push(')');
            }
            ArithExpr::Comma { lhs, rhs } => {
                self.out.push_str("(, ");
                self.arith(*lhs);
                self.out.push(' ');
                self.arith(*rhs);
                self.out.push(')');
            }
            ArithExpr::PreInc { var, .. }
            | ArithExpr::PreDec { var, .. }
            | ArithExpr::PostInc { var, .. }
            | ArithExpr::PostDec { var, .. } => {
                let tag = match expr {
                    ArithExpr::PreInc { .. } => "++pre",
                    ArithExpr::PreDec { .. } => "--pre",
                    ArithExpr::PostInc { .. } => "++post",
                    _ => "--post",
                };
                let _ = write!(self.out, "({tag} ");
                self.sym(*var);
                self.out.push(')');
            }
            ArithExpr::Call { name, args, .. } => {
                self.out.push_str("(call ");
                self.sym(*name);
                for &arg in args {
                    self.out.push(' ');
                    self.arith(arg);
                }
                self.out.push(')');
            }
            ArithExpr::CharCode(sym) => {
                self.out.push('#');
                self.sym(*sym);
            }
            ArithExpr::LeadingZeroInt(raw) => {
                let _ = write!(self.out, "{}", String::from_utf8_lossy(raw.as_bytes()));
            }
            ArithExpr::Format { expr, .. } => {
                self.out.push_str("(fmt ");
                self.arith(*expr);
                self.out.push(')');
            }
            ArithExpr::Error(msg) => {
                let _ = write!(
                    self.out,
                    "(err {:?})",
                    String::from_utf8_lossy(msg.as_bytes())
                );
            }
            ArithExpr::Dynamic(w) => self.word(*w),
        }
        self.active_ariths[idx] = false;
    }

    pub(super) fn cond(&mut self, id: CondId) {
        let idx = id.index();
        let Some((expr, _)) = self.unit.conds.get(idx) else {
            let _ = write!(self.out, "<invalid-{id}>");
            return;
        };
        if self.active_conds[idx] {
            let _ = write!(self.out, "<cycle-{id}>");
            return;
        }
        self.active_conds[idx] = true;

        match expr {
            CondExpr::WordNonEmpty(w) => {
                self.out.push_str("(non-empty ");
                self.word(*w);
                self.out.push(')');
            }
            CondExpr::Unary { op, arg } => {
                self.out.push_str("(unary ");
                self.bytes(op.as_bytes());
                self.out.push(' ');
                self.word(*arg);
                self.out.push(')');
            }
            CondExpr::Binary { op, lhs, rhs } => {
                self.out.push_str("(binary ");
                self.bytes(op.as_bytes());
                self.out.push(' ');
                self.word(*lhs);
                self.out.push(' ');
                self.word(*rhs);
                self.out.push(')');
            }
            CondExpr::Not(inner) => {
                self.out.push_str("(not ");
                self.cond(*inner);
                self.out.push(')');
            }
            CondExpr::And(lhs, rhs) | CondExpr::Or(lhs, rhs) => {
                let tag = if matches!(expr, CondExpr::And(..)) {
                    "and"
                } else {
                    "or"
                };
                let _ = write!(self.out, "({tag} ");
                self.cond(*lhs);
                self.out.push(' ');
                self.cond(*rhs);
                self.out.push(')');
            }
        }
        self.active_conds[idx] = false;
    }
}
