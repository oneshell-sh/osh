use std::fmt::Write as _;

use super::Printer;
use crate::param_flags::{FlagText, FlagTextSource, MatchReport, PadFlag, ZshFlags};
use crate::word::{FishIndex, ParamExpand, ParamOp, ParamTarget, Subscript, ZshModifier};

impl Printer<'_> {
    pub(super) fn param(&mut self, param: &ParamExpand) {
        self.out.push_str("(param ");
        match &param.target {
            ParamTarget::Named(sym) => self.sym(*sym),
            ParamTarget::Positional(n) => w!(self, "${n}"),
            ParamTarget::Special(sp) => w!(self, "{sp:?}"),
            ParamTarget::Nested(inner) => self.param(inner),
        }
        if let Some(sub) = &param.subscript {
            self.out.push_str(" [");
            match sub {
                Subscript::At => self.out.push('@'),
                Subscript::Star => self.out.push('*'),
                Subscript::Index(id) | Subscript::IndexOrKey { arith: id, .. } => self.arith(*id),
                Subscript::Slice { start, end, .. } => {
                    self.arith(*start);
                    self.out.push(',');
                    self.opt_arith(*end);
                }
                Subscript::Key(w) => self.word(*w),
                Subscript::Fish(items) => self.sep_list(items, |p, item| match item {
                    FishIndex::Single(id) => p.arith(*id),
                    FishIndex::Range { start, end } => {
                        p.opt_arith(*start);
                        p.out.push_str("..");
                        p.opt_arith(*end);
                    }
                }),
            }
            self.out.push(']');
        }
        match &param.op {
            ParamOp::None => {}
            ParamOp::Length => self.out.push_str(" :len"),
            ParamOp::Keys { splice } => w!(self, " :keys(splice={splice})"),
            ParamOp::Indirect => self.out.push_str(" :indirect"),
            ParamOp::Default { colon_null, word }
            | ParamOp::AssignDefault { colon_null, word }
            | ParamOp::Alternate { colon_null, word } => {
                let tag = match param.op {
                    ParamOp::Default { .. } => "default",
                    ParamOp::AssignDefault { .. } => "assign-default",
                    _ => "alt",
                };
                w!(self, " :{tag}(colon={colon_null}) ");
                self.word(*word);
            }
            ParamOp::ErrorIfUnset { colon_null, msg } => {
                w!(self, " :err-unset(colon={colon_null})");
                if let Some(w) = msg {
                    self.out.push(' ');
                    self.word(*w);
                }
            }
            ParamOp::AssignAlways { word } => {
                self.out.push_str(" :assign ");
                self.word(*word);
            }
            ParamOp::Filter { pattern, count } => {
                w!(self, " :filter(count={count}) ");
                self.word(*pattern);
            }
            ParamOp::Combine { op, word } => {
                w!(self, " :combine({op:?}) ");
                self.word(*word);
            }
            ParamOp::Slice { offset, length } => {
                self.out.push_str(" :slice ");
                self.arith(*offset);
                self.out.push(' ');
                self.opt_arith(*length);
            }
            ParamOp::SliceText(word) => {
                self.out.push_str(" :slice-text ");
                self.word(*word);
            }
            ParamOp::NamesWithPrefix { separate } => {
                w!(self, " :names-with-prefix(separate={separate})");
            }
            ParamOp::Transform(op) => w!(self, " :transform({op:?})"),
            ParamOp::Trim {
                side,
                longest,
                pattern,
            } => {
                w!(self, " :trim({side},longest={longest}) ");
                self.word(*pattern);
            }
            ParamOp::Replace {
                mode,
                pattern,
                replacement,
            } => {
                w!(self, " :replace({mode:?}) ");
                self.word(*pattern);
                self.out.push(' ');
                self.word(*replacement);
            }
            ParamOp::CaseMod { mode, pattern } => {
                w!(self, " :case({mode:?})");
                if let Some(w) = pattern {
                    self.out.push(' ');
                    self.word(*w);
                }
            }
            ParamOp::BadSubst(msg) => w!(self, " :bad-subst({:?})", msg.as_bytes()),
        }
        if let Some(flags) = &param.zsh_flags {
            self.out.push(' ');
            self.zsh_flags(flags);
        }
        if param.bare_subscript {
            self.out.push_str(" :bare-subscript");
        }
        if !param.modifiers.is_empty() {
            self.out.push_str(" :mods (");
            self.sep_list(&param.modifiers, |p, m| match m {
                ZshModifier::Substitute {
                    pattern,
                    replacement,
                    global,
                } => {
                    sx!(
                        p,
                        ("sub global={global}"),
                        p.word(*pattern),
                        p.word(*replacement)
                    );
                }
                other => w!(p, "{other:?}"),
            });
            self.out.push(')');
        }
        if param.exists_test {
            self.out.push_str(" :exists");
        }
        self.out.push(')');
    }

    /// Prints the flags that are set. Symbols and expressions are written out, so the text does
    /// not depend on how they are numbered.
    fn zsh_flags(&mut self, flags: &ZshFlags) {
        let ZshFlags {
            keep_array,
            assign_array,
            keys,
            values,
            type_name,
            by_name,
            strict,
            extended_glob,
            substring,
            match_index,
            report,
            length_unit,
            char_codes,
            join,
            split,
            case,
            escapes,
            prompt,
            quote,
            named_dirs,
            visible,
            words,
            unique,
            sort,
            pad_left,
            pad_right,
            display_width,
            eval,
        } = flags;
        let MatchReport {
            matched,
            rest,
            begin,
            end,
            length,
        } = *report;
        self.out.push_str("(flags");
        for (set, name) in [
            (*keep_array, "keep-array"),
            (*assign_array, "assign-array"),
            (*keys, "keys"),
            (*values, "values"),
            (*type_name, "type-name"),
            (*by_name, "by-name"),
            (*strict, "strict"),
            (*extended_glob, "extended-glob"),
            (*substring, "substring"),
            (matched, "report-matched"),
            (rest, "report-rest"),
            (begin, "report-begin"),
            (end, "report-end"),
            (length, "report-length"),
            (*char_codes, "char-codes"),
            (*named_dirs, "named-dirs"),
            (*visible, "visible"),
            (*unique, "unique"),
            (*display_width, "display-width"),
            (*eval, "eval"),
        ] {
            if set {
                w!(self, " {name}");
            }
        }
        if let Some(index) = match_index {
            self.out.push(' ');
            self.form("match-index ", |p| p.arith(*index));
        }
        if let Some(unit) = length_unit {
            w!(self, " {unit:?}");
        }
        for (name, text) in [("join", join), ("split", split)] {
            if let Some(text) = text {
                self.flag_text(name, text);
            }
        }
        if let Some(case) = case {
            w!(self, " {case:?}");
        }
        if let Some(escapes) = escapes {
            w!(self, " {escapes:?}");
        }
        if let Some(prompt) = prompt {
            w!(self, " (prompt {prompt:?})");
        }
        if let Some(quote) = quote {
            w!(self, " (quote {quote:?})");
        }
        if let Some(words) = words {
            w!(self, " {words:?}");
        }
        if let Some(sort) = sort {
            w!(self, " {sort:?}");
        }
        for (name, pad) in [("pad-left ", pad_left), ("pad-right ", pad_right)] {
            if let Some(PadFlag { width, fill, once }) = pad {
                self.out.push(' ');
                self.form(name, |p| {
                    p.arith(*width);
                    for (name, text) in [("fill", fill), ("once", once)] {
                        if let Some(text) = text {
                            p.flag_text(name, text);
                        }
                    }
                });
            }
        }
        self.out.push(')');
    }

    fn flag_text(&mut self, name: &str, text: &FlagText) {
        w!(self, " ({name} ");
        match &text.source {
            FlagTextSource::Literal(bytes) => self.bytes(bytes.as_bytes()),
            FlagTextSource::Escaped(bytes) => {
                self.out.push_str("escaped ");
                self.bytes(bytes.as_bytes());
            }
            FlagTextSource::Param(sym) => {
                self.out.push_str("param ");
                self.sym(*sym);
            }
        }
        if text.pattern {
            self.out.push_str(" :pattern");
        }
        self.out.push(')');
    }
}
