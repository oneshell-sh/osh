//! Exclusion-list evaluation for `comparguments` per-set walks.

use osh_core::SmallBytes;

use super::spec::{CaArg, CaDef, CaOpt, ExclItem, ExclTarget};
use super::walk::SetWalk;

impl SetWalk {
    pub(super) fn is_opt_excluded(&self, _def: &CaDef, si: usize, opt: &CaOpt) -> bool {
        if self.excl_all_opts {
            return true;
        }
        if !opt.repeatable && self.used_opts.contains(&opt.name) {
            return true;
        }
        if self.excl_opts.contains(&opt.name) {
            return true;
        }
        if self.excl_groups.contains(&(si, opt.group_idx)) {
            return true;
        }
        if si != 0
            && (self.excl_set_opts.contains(&si)
                || self.excl_set_opt_names.contains(&(si, opt.name.clone())))
        {
            return true;
        }
        if opt.group_idx != 0
            && (self.excl_grp_opts.contains(&(si, opt.group_idx))
                || self
                    .excl_grp_opt_names
                    .contains(&(si, opt.group_idx, opt.name.clone())))
        {
            return true;
        }
        false
    }

    pub(super) fn is_arg_excluded(&self, si: usize, arg: &CaArg) -> bool {
        if self.excl_all_args {
            return true;
        }
        if self.excl_groups.contains(&(si, arg.group_idx)) {
            return true;
        }
        match arg.pos {
            Some(p) => {
                if self.excl_pos_args.contains(&p) {
                    return true;
                }
                if si != 0
                    && (self.excl_set_args.contains(&si) || self.excl_set_pos.contains(&(si, p)))
                {
                    return true;
                }
                if arg.group_idx != 0
                    && (self.excl_grp_args.contains(&(si, arg.group_idx))
                        || self.excl_grp_pos.contains(&(si, arg.group_idx, p)))
                {
                    return true;
                }
            }
            None => {
                if self.excl_rest_arg {
                    return true;
                }
                if si != 0 && (self.excl_set_args.contains(&si) || self.excl_set_rest.contains(&si))
                {
                    return true;
                }
                if arg.group_idx != 0
                    && (self.excl_grp_args.contains(&(si, arg.group_idx))
                        || self.excl_grp_rest.contains(&(si, arg.group_idx)))
                {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn apply_exclusions(
        &mut self,
        def: &CaDef,
        owner_si: usize,
        owner_grp: usize,
        excls: &[SmallBytes],
        explicit_empty: bool,
        protected_prefix: Option<&[u8]>,
    ) {
        // Internal mutual exclusion of `(set)` or `(grp)` unless overridden by explicit `( )`.
        if !explicit_empty {
            if owner_si != 0 && def.sets[owner_si].internal_excl {
                self.exclude_whole_scope(def, def.sets[owner_si].name.as_bytes(), protected_prefix);
            }
            if owner_grp != 0 && def.sets[owner_si].groups[owner_grp].internal_excl {
                let gname = def.sets[owner_si].groups[owner_grp].name.as_bytes();
                self.exclude_whole_scope(def, gname, protected_prefix);
            }
        }

        for raw in excls {
            match def.classify_excl(raw.as_bytes()) {
                ExclTarget::Global(item) => self.apply_global_excl(item, protected_prefix),
                ExclTarget::WholeScope(scope) => {
                    self.exclude_whole_scope(def, scope, protected_prefix);
                }
                ExclTarget::Scoped { scope, item } => {
                    self.apply_scoped_excl(def, scope, item, protected_prefix);
                }
            }
        }
    }

    fn apply_global_excl(&mut self, item: ExclItem<'_>, protected_prefix: Option<&[u8]>) {
        match item {
            ExclItem::AllOpts => {
                if protected_prefix.is_none() {
                    self.excl_all_opts = true;
                }
            }
            ExclItem::AllArgs => self.excl_all_args = true,
            ExclItem::RestArg => self.excl_rest_arg = true,
            ExclItem::PosArg(p) => {
                self.excl_pos_args.insert(p);
            }
            ExclItem::Opt(name) => {
                if !is_protected_opt(name, protected_prefix) {
                    self.excl_opts.insert(SmallBytes::from_slice(name));
                }
            }
        }
    }

    fn exclude_whole_scope(&mut self, def: &CaDef, scope: &[u8], protected_prefix: Option<&[u8]>) {
        if scope.is_empty() {
            return;
        }
        // Check if `scope` matches our own named set (does NOT exclude common set 0!).
        if self.set_idx != 0 && def.sets[self.set_idx].name.as_bytes() == scope {
            if let Some(pref) = protected_prefix {
                for opt in &def.sets[self.set_idx].opts {
                    if !is_protected_opt(opt.name.as_bytes(), Some(pref)) {
                        self.excl_set_opt_names
                            .insert((self.set_idx, opt.name.clone()));
                    }
                }
                self.excl_set_args.insert(self.set_idx);
            } else {
                self.excl_set_opts.insert(self.set_idx);
                self.excl_set_args.insert(self.set_idx);
            }
        }
        // Check groups in visible sets.
        let vis: Vec<usize> = self.visible_sets().collect();
        for si in vis {
            for (gi, grp) in def.sets[si].groups.iter().enumerate().skip(1) {
                if grp.name.as_bytes() == scope {
                    if let Some(pref) = protected_prefix {
                        for opt in &def.sets[si].opts {
                            if opt.group_idx == gi
                                && !is_protected_opt(opt.name.as_bytes(), Some(pref))
                            {
                                self.excl_grp_opt_names.insert((si, gi, opt.name.clone()));
                            }
                        }
                        self.excl_grp_args.insert((si, gi));
                    } else {
                        self.excl_groups.insert((si, gi));
                    }
                }
            }
        }
    }

    fn apply_scoped_excl(
        &mut self,
        def: &CaDef,
        scope: &[u8],
        item: ExclItem<'_>,
        protected_prefix: Option<&[u8]>,
    ) {
        if self.set_idx != 0 && def.sets[self.set_idx].name.as_bytes() == scope {
            let si = self.set_idx;
            match item {
                ExclItem::AllOpts => {
                    self.excl_set_opts.insert(si);
                }
                ExclItem::AllArgs => {
                    self.excl_set_args.insert(si);
                }
                ExclItem::RestArg => {
                    self.excl_set_rest.insert(si);
                }
                ExclItem::PosArg(p) => {
                    self.excl_set_pos.insert((si, p));
                }
                ExclItem::Opt(name) => {
                    if !is_protected_opt(name, protected_prefix) {
                        self.excl_set_opt_names
                            .insert((si, SmallBytes::from_slice(name)));
                    }
                }
            }
        }
        let vis: Vec<usize> = self.visible_sets().collect();
        for si in vis {
            for (gi, grp) in def.sets[si].groups.iter().enumerate().skip(1) {
                if grp.name.as_bytes() == scope {
                    match item {
                        ExclItem::AllOpts => {
                            self.excl_grp_opts.insert((si, gi));
                        }
                        ExclItem::AllArgs => {
                            self.excl_grp_args.insert((si, gi));
                        }
                        ExclItem::RestArg => {
                            self.excl_grp_rest.insert((si, gi));
                        }
                        ExclItem::PosArg(p) => {
                            self.excl_grp_pos.insert((si, gi, p));
                        }
                        ExclItem::Opt(name) => {
                            if !is_protected_opt(name, protected_prefix) {
                                self.excl_grp_opt_names.insert((
                                    si,
                                    gi,
                                    SmallBytes::from_slice(name),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
}

fn is_protected_opt(opt_name: &[u8], protected_prefix: Option<&[u8]>) -> bool {
    let Some(pref) = protected_prefix else {
        return false;
    };
    !pref.is_empty() && opt_name.len() > pref.len() && opt_name.starts_with(pref)
}
