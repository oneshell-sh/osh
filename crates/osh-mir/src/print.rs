use std::fmt::Write as _;

use osh_core::{Interner, Symbol};

use crate::ir::{MirFunction, MirInst, MirTerm};
use crate::types::{CompiledPattern, MirVal};

/// Formats `func` into a deterministic SSA text representation for tests and debugging.
///
/// Handles out-of-bounds references safely without panicking so unverified MIR can
/// still be inspected.
#[must_use]
pub fn format_mir(func: &MirFunction, interner: &Interner) -> String {
    let mut out = String::new();
    fmt_func(func, interner, 0, &mut out);
    out
}

fn indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn push_bytes_escaped(out: &mut String, bytes: &[u8]) {
    out.push('"');
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(char::from(b)),
            _ => {
                let _ = write!(out, "\\x{b:02x}");
            }
        }
    }
    out.push('"');
}

fn push_sym(out: &mut String, interner: &Interner, sym: Symbol) {
    if let Some(bytes) = interner.try_resolve(sym) {
        if let Ok(s) = std::str::from_utf8(bytes)
            && !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            out.push_str(s);
            return;
        }
        push_bytes_escaped(out, bytes);
    } else {
        let _ = write!(out, "sym#{}", sym.as_u32());
    }
}

fn push_val_list(out: &mut String, vals: &[MirVal]) {
    out.push('(');
    for (i, &v) in vals.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{v}");
    }
    out.push(')');
}

fn fmt_func(func: &MirFunction, interner: &Interner, depth: usize, out: &mut String) {
    indent(out, depth);
    out.push_str("fn ");
    match func.name {
        Some(sym) => {
            out.push('@');
            push_sym(out, interner, sym);
        }
        None => out.push_str("<anon>"),
    }
    let _ = writeln!(out, " (dialect={:?}) {{", func.dialect);

    if !func.local_slots.is_empty() {
        indent(out, depth + 1);
        out.push_str("locals:\n");
        for (i, meta) in func.local_slots.iter().enumerate() {
            indent(out, depth + 2);
            let _ = write!(out, "slot{i}: $");
            push_sym(out, interner, meta.name);
            let _ = write!(out, ": {}", meta.speculated_ty);
            if meta.escapes_to_dynamic {
                out.push_str(" [escapes]");
            }
            out.push('\n');
        }
    }

    if !func.patterns.is_empty() {
        indent(out, depth + 1);
        out.push_str("patterns:\n");
        for (i, pat) in func.patterns.iter().enumerate() {
            indent(out, depth + 2);
            let _ = write!(out, "pat{i} = ");
            match pat {
                CompiledPattern::Literal(b) => {
                    out.push_str("lit(");
                    push_bytes_escaped(out, b.as_bytes());
                    out.push(')');
                }
                CompiledPattern::PrefixWildcard { suffix } => {
                    out.push_str("prefix*(");
                    push_bytes_escaped(out, suffix.as_bytes());
                    out.push(')');
                }
                CompiledPattern::SuffixWildcard { prefix } => {
                    out.push_str("suffix*(");
                    push_bytes_escaped(out, prefix.as_bytes());
                    out.push(')');
                }
                CompiledPattern::Contains(b) => {
                    out.push_str("contains(");
                    push_bytes_escaped(out, b.as_bytes());
                    out.push(')');
                }
                CompiledPattern::Glob(b) => {
                    out.push_str("glob(");
                    push_bytes_escaped(out, b.as_bytes());
                    out.push(')');
                }
            }
            out.push('\n');
        }
    }

    if !func.literals.is_empty() {
        indent(out, depth + 1);
        out.push_str("literals:\n");
        for (i, lit) in func.literals.iter().enumerate() {
            indent(out, depth + 2);
            let _ = write!(out, "lit{i} = ");
            push_bytes_escaped(out, lit.as_bytes());
            out.push('\n');
        }
    }

    if !func.deopt_points.is_empty() {
        indent(out, depth + 1);
        out.push_str("deopts:\n");
        for (i, pt) in func.deopt_points.iter().enumerate() {
            indent(out, depth + 2);
            let _ = write!(out, "deopt{i} = pc:{} [", pt.tier1_pc);
            for (j, &(reg, val)) in pt.live_mappings.iter().enumerate() {
                if j > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "r{reg}={val}");
            }
            out.push_str("]\n");
        }
    }

    for (bi, block) in func.blocks.iter().enumerate() {
        indent(out, depth + 1);
        let _ = write!(out, "bb{bi}");
        if !block.params.is_empty() {
            out.push('(');
            for (i, &(val, ty)) in block.params.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{val}: {ty}");
            }
            out.push(')');
        }
        if block.is_loop_header {
            out.push_str(" [loop_header]");
        }
        out.push_str(":\n");

        for (inst, _) in &block.insts {
            indent(out, depth + 2);
            fmt_inst(func, interner, inst, out);
            out.push('\n');
        }
        indent(out, depth + 2);
        fmt_term(&block.term, out);
        out.push('\n');
    }

    for sub in &func.sub_funcs {
        fmt_func(sub, interner, depth + 1, out);
    }

    indent(out, depth);
    out.push_str("}\n");
}

fn fmt_dst(func: &MirFunction, dst: MirVal, out: &mut String) {
    match func.val_type(dst) {
        Some(ty) => {
            let _ = write!(out, "{dst}: {ty} = ");
        }
        None => {
            let _ = write!(out, "{dst}: <invalid> = ");
        }
    }
}

fn fmt_inst(func: &MirFunction, interner: &Interner, inst: &MirInst, out: &mut String) {
    match *inst {
        MirInst::ConstInt { dst, val } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "const.i64 {val}");
        }
        MirInst::ConstFloat { dst, val } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "const.f64 {val}");
        }
        MirInst::ConstBytes { dst, lit } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "const.bytes lit{lit}");
        }
        MirInst::IAdd { dst, lhs, rhs } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "iadd {lhs}, {rhs}");
        }
        MirInst::ISub { dst, lhs, rhs } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "isub {lhs}, {rhs}");
        }
        MirInst::IMul { dst, lhs, rhs } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "imul {lhs}, {rhs}");
        }
        MirInst::IDiv { dst, lhs, rhs } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "idiv {lhs}, {rhs}");
        }
        MirInst::ICmp { dst, op, lhs, rhs } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "icmp.{op} {lhs}, {rhs}");
        }
        MirInst::BoolNot { dst, src } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "bool.not {src}");
        }
        MirInst::IntToStatus { dst, src } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "int_to_status {src}");
        }
        MirInst::LoadLocalInt { dst, slot } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "load.local.i64 {slot}");
        }
        MirInst::StoreLocalInt { slot, val } => {
            let _ = write!(out, "store.local.i64 {slot}, {val}");
        }
        MirInst::LoadLocalBytes { dst, slot } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "load.local.bytes {slot}");
        }
        MirInst::StoreLocalBytes { slot, val } => {
            let _ = write!(out, "store.local.bytes {slot}, {val}");
        }
        MirInst::LoadDynVar {
            dst,
            name,
            cache_slot,
        } => {
            fmt_dst(func, dst, out);
            out.push_str("load.dyn $");
            push_sym(out, interner, name);
            let _ = write!(out, " [ic={cache_slot}]");
        }
        MirInst::StoreDynVar {
            name,
            val,
            cache_slot,
        } => {
            out.push_str("store.dyn $");
            push_sym(out, interner, name);
            let _ = write!(out, ", {val} [ic={cache_slot}]");
        }
        MirInst::GuardEpoch {
            expected_epoch_val,
            deopt,
        } => {
            let _ = write!(out, "guard.epoch {expected_epoch_val}, {deopt}");
        }
        MirInst::GuardInt {
            val,
            dst_int,
            deopt,
        } => {
            fmt_dst(func, dst_int, out);
            let _ = write!(out, "guard.i64 {val}, {deopt}");
        }
        MirInst::BytesLen { dst, src } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "bytes.len {src}");
        }
        MirInst::BytesEq { dst, lhs, rhs } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "bytes.eq {lhs}, {rhs}");
        }
        MirInst::PatternMatch { dst, src, pat } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "pat.match {src}, pat{pat}");
        }
        MirInst::BytesCopy { dst, src, slot } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "bytes.copy {src}, {slot}");
        }
        MirInst::ArrayGet {
            dst,
            arr_slot,
            index,
            one_based,
        } => {
            fmt_dst(func, dst, out);
            let _ = write!(
                out,
                "array.get arr#{arr_slot}[{index}] (one_based={one_based})"
            );
        }
        MirInst::TrimFast {
            dst,
            src,
            pat,
            side,
            longest,
        } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "trim.fast {src}, pat{pat} ({side}, longest={longest})");
        }
        MirInst::ReplaceFast {
            dst,
            src,
            pat,
            rep,
            all,
        } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "replace.fast {src}, pat{pat}, {rep} (all={all})");
        }
        MirInst::AssocGet {
            dst,
            var,
            key,
            cache_slot,
        } => {
            fmt_dst(func, dst, out);
            out.push_str("assoc.get $");
            push_sym(out, interner, var);
            let _ = write!(out, "[{key}] [ic={cache_slot}]");
        }
        MirInst::AssocSet {
            var,
            key,
            val,
            cache_slot,
        } => {
            out.push_str("assoc.set $");
            push_sym(out, interner, var);
            let _ = write!(out, "[{key}], {val} [ic={cache_slot}]");
        }
        MirInst::AssocExists {
            dst,
            var,
            key,
            cache_slot,
        } => {
            fmt_dst(func, dst, out);
            out.push_str("assoc.exists $");
            push_sym(out, interner, var);
            let _ = write!(out, "[{key}] [ic={cache_slot}]");
        }
        MirInst::ParamExpandGeneral { dst, spec, quoted } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "param.expand spec#{spec} (quoted={quoted})");
        }
        MirInst::WordBuild { dst, plan } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "word.build plan#{plan}");
        }
        MirInst::ExecBuiltinFast { dst, builtin, argv } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "exec.builtin {builtin}, {argv}");
        }
        MirInst::ExecSimple {
            dst,
            assigns,
            argv,
            redirs,
        } => {
            fmt_dst(func, dst, out);
            let _ = write!(
                out,
                "exec.simple argv={argv}, assigns={assigns:?}, redirs={redirs:?}"
            );
        }
        MirInst::ExecPipeline {
            dst,
            stages,
            negated,
        } => {
            fmt_dst(func, dst, out);
            let _ = write!(out, "exec.pipeline stages#{stages} (negated={negated})");
        }
        MirInst::ExecSubshell {
            dst,
            sub,
            inprocess_pure,
            redirs,
        } => {
            fmt_dst(func, dst, out);
            let _ = write!(
                out,
                "exec.subshell sub#{sub} (pure={inprocess_pure}, redirs={redirs:?})"
            );
        }
        MirInst::CallShellFunc { dst, target, argv } => {
            fmt_dst(func, dst, out);
            out.push_str("call.shell @");
            push_sym(out, interner, target);
            let _ = write!(out, "({argv})");
        }
        MirInst::Safepoint { deopt } => {
            let _ = write!(out, "safepoint {deopt}");
        }
        MirInst::LoopBackedgeTick { loop_id, deopt } => {
            let _ = write!(out, "loop.tick loop#{loop_id}, {deopt}");
        }
    }
}

fn fmt_term(term: &MirTerm, out: &mut String) {
    match term {
        MirTerm::Jump { target, args } => {
            let _ = write!(out, "jump {target}");
            push_val_list(out, args);
        }
        MirTerm::Branch {
            cond,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } => {
            let _ = write!(out, "br {cond}, {then_bb}");
            push_val_list(out, then_args);
            let _ = write!(out, ", {else_bb}");
            push_val_list(out, else_args);
        }
        MirTerm::SwitchBytes {
            scrutinee,
            table,
            default_bb,
        } => {
            let _ = write!(
                out,
                "switch.bytes {scrutinee}, table#{table}, default={default_bb}"
            );
        }
        MirTerm::Return { status } => {
            let _ = write!(out, "ret {status}");
        }
    }
}
