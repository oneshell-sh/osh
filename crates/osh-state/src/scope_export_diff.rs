//! O(touched) per-turn exported variable diff tracking for host agent sessions.

use std::collections::BTreeMap;

use osh_core::{DialectId, Interner, SmallBytes, Symbol};
use rustc_hash::FxHashMap;

use crate::number_format::{format_var_float, format_var_int};
use crate::scope::{ScopeCell, ScopeFrame, ScopeKind, ScopeStack, VarSlot};
use crate::value::{Value, VarFlags};

/// Visible exported representation of a symbol captured at first touch in a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ExportSnap {
    Absent,
    Scalar(SmallBytes),
    Nameref {
        target: Symbol,
        subscript: Option<SmallBytes>,
    },
}

impl ExportSnap {
    fn format(&self, interner: &Interner) -> Option<SmallBytes> {
        match self {
            Self::Absent => None,
            Self::Scalar(val) => Some(val.clone()),
            Self::Nameref { target, subscript } => {
                let target_bytes = interner.try_resolve(*target)?;
                let mut buf = Vec::with_capacity(
                    target_bytes.len() + subscript.as_ref().map_or(0, |s| s.len() + 2),
                );
                buf.extend_from_slice(target_bytes);
                if let Some(sub) = subscript {
                    buf.push(b'[');
                    buf.extend_from_slice(sub.as_bytes());
                    buf.push(b']');
                }
                if let Some(nul) = buf.iter().position(|&b| b == 0) {
                    buf.truncate(nul);
                }
                Some(SmallBytes::from_slice(&buf))
            }
        }
    }
}

/// Tracks the pre-turn visible value of each variable symbol touched while active.
///
/// Cloning always yields an inactive empty log so shell state snapshots never capture an
/// in-flight diff map.
#[derive(Debug, Default)]
pub(crate) struct ExportDiffLog {
    map: Option<FxHashMap<Symbol, ExportSnap>>,
}

impl Clone for ExportDiffLog {
    fn clone(&self) -> Self {
        Self::default()
    }
}

fn format_exported_value(slot: &VarSlot) -> Option<SmallBytes> {
    let val = slot.value.as_ref()?;
    if matches!(
        val,
        Value::DenseArray(_) | Value::SparseArray(_) | Value::AssocArray(_)
    ) && !slot.flags.contains(VarFlags::PATH_SPLIT)
    {
        return None;
    }
    let sep = if slot.flags.contains(VarFlags::PATH_SPLIT) {
        slot.tied_peer.map_or(b':', |(_, delim)| delim)
    } else {
        b' '
    };
    let scalar = match val {
        Value::Integer(n) => format_var_int(*n, slot.flags, false, false),
        Value::Float(f) => format_var_float(*f, slot.flags),
        _ => val.to_scalar_bytes(sep),
    };
    let raw = scalar.as_bytes();
    match raw.iter().position(|&b| b == 0) {
        Some(pos) => Some(SmallBytes::from_slice(&raw[..pos])),
        None => Some(scalar),
    }
}

impl ScopeStack {
    /// Starts recording touched variables for an O(touched) exported environment diff.
    pub fn begin_export_diff(&mut self) {
        self.export_diff.map = Some(FxHashMap::default());
    }

    /// Snapshots `sym`'s current visible exported value the first time it is touched in a turn.
    ///
    /// Costs one predicted branch when export-diff tracking is inactive.
    #[inline]
    pub fn note_export_sym(&mut self, sym: Symbol) {
        let Some(ref log) = self.export_diff.map else {
            return;
        };
        if log.contains_key(&sym) {
            return;
        }
        let prev = self.visible_exported_snap(sym);
        if let Some(ref mut log) = self.export_diff.map {
            log.insert(sym, prev);
        }
    }

    pub(crate) fn note_export_frame(&mut self, frame: &ScopeFrame) {
        if self.export_diff.map.is_none() || frame.slots.is_empty() {
            return;
        }
        for cell in &frame.slots {
            if let Some(sym) = cell.name() {
                self.note_export_sym(sym);
            }
        }
    }

    pub(crate) fn note_export_top_frame(&mut self) {
        if self.export_diff.map.is_none() {
            return;
        }
        let Some(top) = self.frames.last() else {
            return;
        };
        if top.slots.is_empty() {
            return;
        }
        let syms: Vec<Symbol> = top.slots.iter().filter_map(ScopeCell::name).collect();
        for sym in syms {
            self.note_export_sym(sym);
        }
    }

    /// Ends export-diff tracking and returns sorted `(changed, unset)` pairs since begin.
    ///
    /// Excludes `$_`, empty names, and names containing `=` or NUL to match `export_env_pairs`.
    pub fn finish_export_diff(
        &mut self,
        interner: &Interner,
    ) -> (BTreeMap<String, String>, Vec<String>) {
        let Some(log) = self.export_diff.map.take() else {
            return (BTreeMap::new(), Vec::new());
        };
        if log.is_empty() {
            return (BTreeMap::new(), Vec::new());
        }
        let mut changed = BTreeMap::new();
        let mut unset = Vec::new();
        for (sym, prev) in log {
            let Some(key_bytes) = interner.try_resolve(sym) else {
                continue;
            };
            if key_bytes.is_empty()
                || key_bytes == b"_"
                || key_bytes.contains(&0)
                || key_bytes.contains(&b'=')
            {
                continue;
            }
            let cur = self.visible_exported_snap(sym);
            if cur == prev {
                continue;
            }
            let prev_val = prev.format(interner);
            let cur_val = cur.format(interner);
            if cur_val == prev_val {
                continue;
            }
            let key = String::from_utf8_lossy(key_bytes).into_owned();
            match cur_val {
                Some(val) => {
                    changed.insert(key, String::from_utf8_lossy(val.as_bytes()).into_owned());
                }
                None => unset.push(key),
            }
        }
        unset.sort();
        (changed, unset)
    }

    fn visible_exported_snap(&self, sym: Symbol) -> ExportSnap {
        for frame in self.frames.iter().rev() {
            let Some(slot_idx) = frame.find_slot(sym) else {
                continue;
            };
            let is_bash_fn = matches!(
                frame.kind,
                ScopeKind::Function {
                    dialect: DialectId::Bash,
                    ..
                }
            );
            match &frame.slots[slot_idx] {
                ScopeCell::Slot(slot) if slot.flags.contains(VarFlags::EXPORT) => {
                    return format_exported_value(slot).map_or(ExportSnap::Absent, ExportSnap::Scalar);
                }
                ScopeCell::Slot(slot) if is_bash_fn && slot.value.is_none() => {}
                ScopeCell::Nameref {
                    target: Some(target),
                    subscript,
                    flags,
                    ..
                } if flags.contains(VarFlags::EXPORT) => {
                    return ExportSnap::Nameref {
                        target: *target,
                        subscript: subscript.clone(),
                    };
                }
                ScopeCell::Slot(_) | ScopeCell::UnsetShadow { .. } | ScopeCell::Nameref { .. } => {
                    return ExportSnap::Absent;
                }
                ScopeCell::Tombstone => {}
            }
        }
        ExportSnap::Absent
    }

    /// Computes the currently visible exported value for `sym`, matching `export_env_pairs`.
    #[must_use]
    pub fn visible_exported_value(&self, sym: Symbol) -> Option<SmallBytes> {
        match self.visible_exported_snap(sym) {
            ExportSnap::Scalar(val) => Some(val),
            ExportSnap::Absent | ExportSnap::Nameref { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShellState;
    use osh_hir::AssignScope;

    #[test]
    fn export_diff_tracks_changes_unsets_and_noops() {
        let mut sh = ShellState::new(DialectId::Bash, false);
        let opts = sh.core.options;
        let sym_a = sh.intern_str("A");
        let sym_b = sh.intern_str("B");
        let sym_c = sh.intern_str("C");
        let sym_d = sh.intern_str("D");
        let sym_u = sh.intern_str("_");
        let sym_fn = sh.intern_str("f");

        sh.core
            .scopes
            .set_var(
                sym_a,
                Value::Scalar("old".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        sh.core
            .scopes
            .set_var(
                sym_b,
                Value::Scalar("gone".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        sh.core
            .scopes
            .set_var(
                sym_c,
                Value::Scalar("priv".into()),
                AssignScope::Global,
                &opts,
            )
            .unwrap();

        // 1. Export, overwrite, unset, non-exported->export, and `_` exclusion.
        sh.core.scopes.begin_export_diff();
        sh.core
            .scopes
            .set_var(
                sym_a,
                Value::Scalar("mid".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        sh.core
            .scopes
            .set_var(
                sym_a,
                Value::Scalar("new".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        let _ = sh.core.scopes.unset_var(sym_b).unwrap();
        sh.core
            .scopes
            .set_var(
                sym_c,
                Value::Scalar("pub".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        sh.core
            .scopes
            .set_var(
                sym_d,
                Value::Scalar("tmp".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        let _ = sh.core.scopes.unset_var(sym_d).unwrap();
        sh.core
            .scopes
            .set_var(
                sym_u,
                Value::Scalar("ignored".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert_eq!(changed.get("A").map(String::as_str), Some("new"));
        assert_eq!(changed.get("C").map(String::as_str), Some("pub"));
        assert!(!changed.contains_key("D"));
        assert!(!changed.contains_key("_"));
        assert_eq!(unset, vec!["B".to_owned()]);

        // 2. Round-trip back to original value is a no-op.
        sh.core.scopes.begin_export_diff();
        sh.core
            .scopes
            .set_var(
                sym_a,
                Value::Scalar("other".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        sh.core
            .scopes
            .set_var(
                sym_a,
                Value::Scalar("new".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert!(changed.is_empty());
        assert!(unset.is_empty());

        // 3. `export -n` marks variable unset.
        sh.core.scopes.begin_export_diff();
        sh.core.scopes.note_export_sym(sym_c);
        let fi = 0;
        let si = sh.core.scopes.frames[fi].find_slot(sym_c).unwrap();
        if let ScopeCell::Slot(ref mut slot) = sh.core.scopes.frames[fi].slots[si] {
            slot.flags.remove(VarFlags::EXPORT);
        }
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert!(changed.is_empty());
        assert_eq!(unset, vec!["C".to_owned()]);

        // 4. `local -x` inside a function leaves diff empty after return.
        sh.core.scopes.begin_export_diff();
        sh.push_function_frame(sym_fn, DialectId::Bash, Vec::new());
        sh.core
            .scopes
            .declare_local(
                sym_a,
                Some(Value::Scalar("local".into())),
                VarFlags::LOCAL | VarFlags::EXPORT,
            )
            .unwrap();
        let _ = sh.pop_function_frame();
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert!(changed.is_empty());
        assert!(unset.is_empty());

        // 5. TempEnv push/pop is a no-op.
        sh.core.scopes.begin_export_diff();
        assert!(
            sh.core
                .scopes
                .try_push_simple_temp_env(sym_d, SmallBytes::from("temp"), &opts)
        );
        let _ = sh.core.scopes.pop_frame();
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert!(changed.is_empty());
        assert!(unset.is_empty());

        // 6. Cloning does not copy active diff logs.
        sh.core.scopes.begin_export_diff();
        sh.core
            .scopes
            .set_var(sym_d, Value::Scalar("x".into()), AssignScope::Export, &opts)
            .unwrap();
        let mut cloned = sh.core.scopes.clone();
        let (cc, cu) = cloned.finish_export_diff(&sh.core.interner);
        assert!(cc.is_empty() && cu.is_empty());
        let (oc, ou) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert_eq!(oc.get("D").map(String::as_str), Some("x"));
        assert!(ou.is_empty());
    }

    #[test]
    fn export_diff_handles_allexport_and_nul_truncation() {
        let mut bash = ShellState::new(DialectId::Bash, false);
        let _ = bash.set_zsh_option("allexport", true);
        let opts = bash.core.options;
        let sym = bash.intern_str("ALX");
        bash.core.scopes.begin_export_diff();
        bash.core
            .scopes
            .set_var(
                sym,
                Value::Scalar("ab\0cd".into()),
                AssignScope::Default,
                &opts,
            )
            .unwrap();
        let (changed, unset) = bash.core.scopes.finish_export_diff(&bash.core.interner);
        assert_eq!(changed.get("ALX").map(String::as_str), Some("abcd"));
        assert!(unset.is_empty());

        // Zsh allows embedded NULs in scalars, so export truncation at the first NUL applies.
        let mut zsh = ShellState::new(DialectId::Zsh, false);
        let opts = zsh.core.options;
        let sym = zsh.intern_str("NULX");
        zsh.core.scopes.begin_export_diff();
        zsh.core
            .scopes
            .set_var(
                sym,
                Value::Scalar("ab\0cd".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        let (changed, unset) = zsh.core.scopes.finish_export_diff(&zsh.core.interner);
        assert_eq!(changed.get("NULX").map(String::as_str), Some("ab"));
        assert!(unset.is_empty());
    }

    #[test]
    fn export_diff_tracks_exported_nameref_and_target_mutations() {
        let mut sh = ShellState::new(DialectId::Bash, false);
        let opts = sh.core.options;
        let sym_r = sh.intern_str("NR");
        let sym_t1 = sh.intern_str("TGT1");
        let sym_t2 = sh.intern_str("TGT2");

        // 1. Declaring an exported nameref reports it in `changed`.
        sh.core.scopes.begin_export_diff();
        sh.core
            .scopes
            .declare_nameref_sub(sym_r, sym_t1, None, VarFlags::EXPORT);
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert_eq!(changed.get("NR").map(String::as_str), Some("TGT1"));
        assert!(unset.is_empty());

        // 2. Retargeting an exported nameref reports the new target.
        sh.core.scopes.begin_export_diff();
        sh.core
            .scopes
            .update_nameref_cell(
                0,
                sym_r,
                Some((sym_t2, Some(SmallBytes::from("0")))),
                VarFlags::empty(),
                VarFlags::empty(),
            );
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert_eq!(changed.get("NR").map(String::as_str), Some("TGT2[0]"));
        assert!(unset.is_empty());

        // 3. Removing EXPORT flag from a nameref reports it in `unset`.
        sh.core.scopes.begin_export_diff();
        sh.core
            .scopes
            .update_nameref_cell(0, sym_r, None, VarFlags::empty(), VarFlags::EXPORT);
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert!(changed.is_empty());
        assert_eq!(unset, vec!["NR".to_owned()]);

        // 4. Re-exporting a nameref and then unsetting it via `unset_nameref_self`.
        sh.core.scopes.begin_export_diff();
        sh.core
            .scopes
            .update_nameref_cell(0, sym_r, None, VarFlags::EXPORT, VarFlags::empty());
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert_eq!(changed.get("NR").map(String::as_str), Some("TGT2[0]"));
        assert!(unset.is_empty());

        sh.core.scopes.begin_export_diff();
        assert!(sh.core.scopes.unset_nameref_self(sym_r).unwrap());
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert!(changed.is_empty());
        assert_eq!(unset, vec!["NR".to_owned()]);

        // 5. Assigning/unsetting through a plain nameref updates an exported target.
        sh.core
            .scopes
            .set_var(
                sym_t1,
                Value::Scalar("init".into()),
                AssignScope::Export,
                &opts,
            )
            .unwrap();
        sh.core
            .scopes
            .declare_nameref_sub(sym_r, sym_t1, None, VarFlags::empty());

        sh.core.scopes.begin_export_diff();
        sh.core
            .scopes
            .set_var(
                sym_r,
                Value::Scalar("via-ref".into()),
                AssignScope::Default,
                &opts,
            )
            .unwrap();
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert_eq!(changed.get("TGT1").map(String::as_str), Some("via-ref"));
        assert!(!changed.contains_key("NR"));
        assert!(unset.is_empty());

        sh.core.scopes.begin_export_diff();
        assert!(sh.core.scopes.unset_var_bash(sym_r, true).unwrap());
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert!(changed.is_empty());
        assert_eq!(unset, vec!["TGT1".to_owned()]);

        // 6. Declaring +n converts an exported nameref to a plain exported scalar cleanly.
        sh.core
            .scopes
            .declare_nameref_sub(sym_r, sym_t1, None, VarFlags::EXPORT);
        sh.core.scopes.begin_export_diff();
        sh.core.scopes.remove_nameref_attr(
            0,
            sym_r,
            Some(SmallBytes::from("TGT1")),
            VarFlags::empty(),
            VarFlags::empty(),
        );
        let (changed, unset) = sh.core.scopes.finish_export_diff(&sh.core.interner);
        assert!(changed.is_empty() && unset.is_empty());
    }
}
