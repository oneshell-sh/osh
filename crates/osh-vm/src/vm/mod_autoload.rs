//! Runtime module feature autoloading (`zmodload -aF`, `-ab`, `-ap`, `-ac`).

use osh_core::SmallBytes;
use osh_state::zsh_tables::{ModuleFeature, ModuleFeatureKind};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Result of checking/triggering a module autoload for a feature `(kind, name)`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum ModAutoloadOutcome {
    /// No autoload rule matched `(kind, name)` (caller continues normal lookup).
    NotRegistered,
    /// Autoload loaded the module and `(kind, name)` is now enabled.
    Loaded,
    /// Autoload fired, emitted its diagnostic to stderr, and cancelled the bad feature.
    Failed,
}

/// Finds an unloaded module that has an active autoload registration for `feat`.
fn find_autoload_module<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    feat: &ModuleFeature,
) -> Option<SmallBytes> {
    if ctx.state.session.modules.is_empty()
        && ctx
            .state
            .session
            .modules
            .features
            .all_autoload_features()
            .next()
            .is_none()
        && ctx
            .state
            .session
            .modules
            .features
            .legacy_autoloads()
            .next()
            .is_none()
    {
        return None;
    }
    for (mod_name, feats) in ctx.state.session.modules.features.all_autoload_features() {
        if ctx.state.session.modules.is_loaded(mod_name.as_bytes()) {
            continue;
        }
        if feats.iter().any(|(f, enabled)| *enabled && f == feat) {
            return Some(mod_name.clone());
        }
    }
    for (f, mod_name) in ctx.state.session.modules.features.legacy_autoloads() {
        if f == feat && !ctx.state.session.modules.is_loaded(mod_name.as_bytes()) {
            return Some(mod_name.clone());
        }
    }
    None
}

/// Triggers module autoloading if `(kind, name)` is registered as an autoloaded feature
/// on an unloaded module.
///
/// Validates all autoloaded features registered for that module (cancelling invalid ones
/// with Zsh's `autoload cancelled` diagnostic) while succeeding when the triggered feature
/// itself is valid (`V01 #17, #18, #22, #24`).
pub(crate) fn try_autoload_module_feature<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    kind: ModuleFeatureKind,
    name: &[u8],
) -> Result<ModAutoloadOutcome, VmError> {
    // Fast path: skip allocation when no autoloads exist at all.
    if !ctx.state.session.modules.features.has_any_autoloads() {
        return Ok(ModAutoloadOutcome::NotRegistered);
    }
    let target = ModuleFeature::new(kind, SmallBytes::from_slice(name));
    let Some(raw_mod) = find_autoload_module(ctx, &target) else {
        return Ok(ModAutoloadOutcome::NotRegistered);
    };
    let canon = SmallBytes::from_slice(
        ctx.state
            .session
            .modules
            .features
            .resolve_alias(raw_mod.as_bytes()),
    );

    // Snapshot all enabled autoload features registered for this module before loading.
    let mut pending_feats: Vec<ModuleFeature> = ctx
        .state
        .session
        .modules
        .features
        .autoload_features(raw_mod.as_bytes())
        .map(|list| {
            list.iter()
                .filter_map(|(f, en)| (*en).then_some(f.clone()))
                .collect()
        })
        .unwrap_or_default();
    let legacy_for_mod: Vec<ModuleFeature> = ctx
        .state
        .session
        .modules
        .features
        .legacy_autoloads()
        .filter_map(|(f, m)| {
            (m.as_bytes() == raw_mod.as_bytes() || m.as_bytes() == canon.as_bytes())
                .then_some(f.clone())
        })
        .collect();
    for f in &legacy_for_mod {
        if !pending_feats.contains(f) {
            pending_feats.push(f.clone());
        }
    }

    // Load the module via `zmodload`.
    let load_status = ctx.builtins.run_builtin(
        b"zmodload",
        std::slice::from_ref(&canon),
        ctx.state,
        ctx.world,
        ctx.host,
    )?;

    if !load_status.is_success() || !ctx.state.session.modules.is_loaded(canon.as_bytes()) {
        ctx.state
            .session
            .modules
            .features
            .remove_autoload_feature(raw_mod.as_bytes(), &target);
        ctx.state
            .session
            .modules
            .features
            .remove_legacy_autoload(&target);
        return Ok(ModAutoloadOutcome::Failed);
    }

    // Validate every autoloaded feature for this module against the loaded module's real features.
    let valid_feats: Vec<ModuleFeature> = ctx
        .state
        .session
        .modules
        .features
        .enabled_features(canon.as_bytes())
        .map(<[ModuleFeature]>::to_vec)
        .unwrap_or_default();

    let mut target_valid = valid_feats.contains(&target);
    for feat in &pending_feats {
        if !valid_feats.contains(feat) {
            let msg = format!(
                "module `{}' has no such feature: `{}': autoload cancelled",
                String::from_utf8_lossy(canon.as_bytes()),
                String::from_utf8_lossy(feat.format_spec().as_bytes()),
            );
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
            ctx.state
                .session
                .modules
                .features
                .remove_autoload_feature(raw_mod.as_bytes(), feat);
            ctx.state
                .session
                .modules
                .features
                .remove_legacy_autoload(feat);
            if *feat == target {
                target_valid = false;
            }
        }
    }

    if target_valid {
        Ok(ModAutoloadOutcome::Loaded)
    } else {
        let kind_label = match kind {
            ModuleFeatureKind::Builtin => Some("builtin"),
            ModuleFeatureKind::Param => Some("parameter"),
            ModuleFeatureKind::MathFunc => Some("math function"),
            ModuleFeatureKind::Condition | ModuleFeatureKind::InfixCond => None,
        };
        if let Some(label) = kind_label {
            let msg = format!(
                "autoloading module {} failed to define {label}: {}",
                String::from_utf8_lossy(canon.as_bytes()),
                String::from_utf8_lossy(name),
            );
            crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        }
        Ok(ModAutoloadOutcome::Failed)
    }
}
