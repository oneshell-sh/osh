//! Full Zsh 5.9 `zmodload` builtin entry point: option parsing, aliases (`-A`/`-R`),
//! dependencies (`-d`), legacy autoloads (`-ab`/`-ac`/`-ap`/`-af`), load/unload,
//! and dispatch to `zmodload_features` for `-F` feature operations.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::zsh_tables::{ModuleFeature, ModuleFeatureKind};
use osh_state::{ModuleState, ShellState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{write_all_fd, write_builtin_stderr};
use crate::zmodload_catalog::{
    DEFAULT_MODDEPS, catalog_features, feature_kind_error_label, is_module_available, lookup_module,
};
use crate::zmodload_features::{
    apply_feature_disable, apply_feature_enable, current_enabled_features,
    handle_feature_autoloads, handle_feature_ops,
};

#[derive(Default)]
pub(crate) struct ZmodloadOpts {
    pub query_loaded: bool,
    pub ignore_errors: bool,
    pub silent: bool,
    pub unload: bool,
    pub feature_mode: bool,
    pub list_features: bool,
    pub list_commands: bool,
    pub autoload: bool,
    pub alias_mode: bool,
    pub remove_alias: bool,
    pub dep_mode: bool,
    pub infix_cond: bool,
    pub kind_builtin: bool,
    pub kind_cond: bool,
    pub kind_param: bool,
    pub kind_mathfunc: bool,
    pub array_param: Option<SmallBytes>,
}

/// `zmodload [-eiuFlLaAbcpfIRd] [-P array] [module [feature ...]]`
pub(crate) fn builtin_zmodload<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut opts = ZmodloadOpts::default();
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'e' => opts.query_loaded = true,
            b'i' => opts.ignore_errors = true,
            b's' => opts.silent = true,
            b'u' => opts.unload = true,
            b'F' => opts.feature_mode = true,
            b'l' => opts.list_features = true,
            b'L' => opts.list_commands = true,
            b'a' => opts.autoload = true,
            b'A' => opts.alias_mode = true,
            b'R' => opts.remove_alias = true,
            b'd' => opts.dep_mode = true,
            b'I' => opts.infix_cond = true,
            b'b' => opts.kind_builtin = true,
            b'c' => opts.kind_cond = true,
            b'p' => opts.kind_param = true,
            b'f' => opts.kind_mathfunc = true,
            b'P' => match fp.take_arg_or_err(state, world, "zmodload", b'P') {
                Ok(v) => opts.array_param = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "zmodload", c)),
        }
    }

    let rest = fp.rest();

    if opts.alias_mode {
        return handle_aliases(&opts, rest, state, world);
    }
    if opts.remove_alias {
        return handle_remove_aliases(rest, state, world);
    }
    if opts.dep_mode {
        return handle_deps(&opts, rest, state, world);
    }
    if !opts.feature_mode
        && let Some(kind) = selected_legacy_kind(&opts)
    {
        return handle_legacy_autoloads(&opts, kind, rest, state, world);
    }
    if opts.feature_mode && opts.autoload {
        return handle_feature_autoloads(&opts, rest, state, world);
    }
    if opts.feature_mode {
        return handle_feature_ops(&opts, rest, state, world);
    }
    if opts.query_loaded {
        return handle_query_loaded(rest, state);
    }
    if opts.unload {
        return handle_unload(&opts, rest, state, world);
    }
    if rest.is_empty() {
        return handle_list_loaded(&opts, state, world);
    }
    handle_load(&opts, rest, state, world)
}

fn selected_legacy_kind(opts: &ZmodloadOpts) -> Option<ModuleFeatureKind> {
    if opts.kind_builtin {
        Some(ModuleFeatureKind::Builtin)
    } else if opts.kind_cond {
        Some(if opts.infix_cond {
            ModuleFeatureKind::InfixCond
        } else {
            ModuleFeatureKind::Condition
        })
    } else if opts.kind_param {
        Some(ModuleFeatureKind::Param)
    } else if opts.kind_mathfunc {
        Some(ModuleFeatureKind::MathFunc)
    } else {
        None
    }
}

pub(crate) fn resolve_module_name(state: &ShellState, raw: &[u8]) -> SmallBytes {
    SmallBytes::from_slice(state.session.modules.features.resolve_alias(raw))
}

pub(crate) fn is_module_loaded(state: &ShellState, canon: &[u8]) -> bool {
    if canon == b"zsh/main" {
        state.session.modules.features.is_main_loaded()
    } else {
        state.session.modules.is_loaded(canon)
    }
}

fn handle_aliases<W: OsWorld>(
    opts: &ZmodloadOpts,
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if rest.is_empty() {
        let mut pairs: Vec<(&[u8], &[u8])> = state
            .session
            .modules
            .features
            .aliases()
            .map(|(a, t)| (a.as_bytes(), t.as_bytes()))
            .collect();
        pairs.sort_unstable();
        let mut out = Vec::new();
        for (alias, target) in pairs {
            format_alias_line(opts.list_commands, alias, target, &mut out);
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    let mut out = Vec::new();
    for arg in rest {
        let b = arg.as_bytes();
        if let Some(eq) = b.iter().position(|&c| c == b'=') {
            state.session.modules.features.set_alias(
                SmallBytes::from_slice(&b[..eq]),
                SmallBytes::from_slice(&b[eq + 1..]),
            );
        } else if let Some(t) = state
            .session
            .modules
            .features
            .aliases()
            .find(|(a, _)| a.as_bytes() == b)
            .map(|(_, t)| t.as_bytes())
        {
            format_alias_line(opts.list_commands, b, t, &mut out);
        } else {
            write_builtin_stderr(
                state,
                world,
                "zmodload",
                &format!("no such module alias: {}", String::from_utf8_lossy(b)),
            );
            status = ExitStatus::FAILURE;
        }
    }
    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(status)
}

fn format_alias_line(list_commands: bool, alias: &[u8], target: &[u8], out: &mut Vec<u8>) {
    if list_commands {
        out.extend_from_slice(b"zmodload -A ");
        out.extend_from_slice(alias);
        out.push(b'=');
        out.extend_from_slice(target);
    } else {
        out.extend_from_slice(alias);
        out.extend_from_slice(b" -> ");
        out.extend_from_slice(target);
    }
    out.push(b'\n');
}

fn handle_remove_aliases<W: OsWorld>(
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut status = ExitStatus::SUCCESS;
    for arg in rest {
        if state
            .session
            .modules
            .features
            .remove_alias(arg.as_bytes())
            .is_none()
        {
            write_builtin_stderr(
                state,
                world,
                "zmodload",
                &format!(
                    "no such module alias: {}",
                    String::from_utf8_lossy(arg.as_bytes())
                ),
            );
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

const DEPS_SEEDED_KEY: &[u8] = b"zsh/\0deps_seeded";

fn ensure_default_deps_seeded(state: &mut ShellState) {
    if state
        .session
        .modules
        .features
        .all_deps()
        .any(|(m, _)| m.as_bytes() == DEPS_SEEDED_KEY)
    {
        return;
    }
    state
        .session
        .modules
        .features
        .add_deps(SmallBytes::from_slice(DEPS_SEEDED_KEY), &[]);
    for &(mod_name, deps) in DEFAULT_MODDEPS {
        let dep_vals: Vec<SmallBytes> = deps.iter().map(|&d| SmallBytes::from(d)).collect();
        state
            .session
            .modules
            .features
            .add_deps(SmallBytes::from(mod_name), &dep_vals);
    }
}

fn handle_deps<W: OsWorld>(
    opts: &ZmodloadOpts,
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    ensure_default_deps_seeded(state);
    if rest.is_empty() {
        let mut entries: Vec<(&[u8], &[SmallBytes])> = state
            .session
            .modules
            .features
            .all_deps()
            .filter(|(m, _)| m.as_bytes() != DEPS_SEEDED_KEY)
            .map(|(m, d)| (m.as_bytes(), d))
            .collect();
        entries.sort_unstable_by_key(|&(m, _)| m);
        let mut out = Vec::new();
        for (mod_name, deps) in entries {
            if opts.list_commands {
                out.extend_from_slice(b"zmodload -d ");
                out.extend_from_slice(mod_name);
            } else {
                out.extend_from_slice(mod_name);
                out.push(b':');
            }
            for d in deps {
                out.push(b' ');
                out.extend_from_slice(d.as_bytes());
            }
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mod_name = rest[0].clone();
    if opts.unload {
        state
            .session
            .modules
            .features
            .remove_deps(mod_name.as_bytes(), &rest[1..]);
    } else if rest.len() > 1 {
        state
            .session
            .modules
            .features
            .add_deps(mod_name, &rest[1..]);
    }
    Ok(ExitStatus::SUCCESS)
}

fn handle_legacy_autoloads<W: OsWorld>(
    opts: &ZmodloadOpts,
    kind: ModuleFeatureKind,
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if opts.unload {
        let mut status = ExitStatus::SUCCESS;
        let label = feature_kind_error_label(kind);
        for name in rest {
            let feat = ModuleFeature::new(kind, name.clone());
            let removed = state
                .session
                .modules
                .features
                .remove_legacy_autoload(&feat)
                .is_some()
                || (kind == ModuleFeatureKind::Condition
                    && state
                        .session
                        .modules
                        .features
                        .remove_legacy_autoload(&ModuleFeature::new(
                            ModuleFeatureKind::InfixCond,
                            name.clone(),
                        ))
                        .is_some());
            if !removed && !opts.ignore_errors {
                write_builtin_stderr(
                    state,
                    world,
                    "zmodload",
                    &format!(
                        "{}: no such {label}",
                        String::from_utf8_lossy(name.as_bytes())
                    ),
                );
                status = ExitStatus::FAILURE;
            }
        }
        return Ok(status);
    }

    if rest.is_empty() {
        let mut items: Vec<(&[u8], &[u8])> = state
            .session
            .modules
            .features
            .legacy_autoloads()
            .filter(|(f, _)| f.kind == kind)
            .map(|(f, m)| (f.name.as_bytes(), m.as_bytes()))
            .collect();
        items.sort_unstable();
        let mut out = Vec::new();
        for (name, mod_name) in items {
            if opts.list_commands {
                out.extend_from_slice(b"zmodload -a");
                out.push(kind.prefix_byte().to_ascii_lowercase());
                out.push(b' ');
                out.extend_from_slice(mod_name);
                out.push(b' ');
                out.extend_from_slice(name);
            } else {
                out.extend_from_slice(name);
                out.extend_from_slice(b" (");
                out.extend_from_slice(mod_name);
                out.push(b')');
            }
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mod_name = rest[0].clone();
    let targets = if rest.len() == 1 {
        &rest[0..1]
    } else {
        &rest[1..]
    };
    for name in targets {
        state
            .session
            .modules
            .features
            .add_legacy_autoload(ModuleFeature::new(kind, name.clone()), mod_name.clone());
    }
    Ok(ExitStatus::SUCCESS)
}

fn handle_query_loaded(rest: &[SmallBytes], state: &ShellState) -> Result<ExitStatus, VmError> {
    for m in rest {
        let canon = resolve_module_name(state, m.as_bytes());
        if !is_module_loaded(state, canon.as_bytes()) {
            return Ok(ExitStatus::FAILURE);
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn handle_unload<W: OsWorld>(
    opts: &ZmodloadOpts,
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut status = ExitStatus::SUCCESS;
    for m in rest {
        let canon = resolve_module_name(state, m.as_bytes());
        if canon.as_bytes() == b"zsh/main" {
            if !state.session.modules.features.is_main_loaded() {
                if !opts.ignore_errors {
                    write_builtin_stderr(
                        state,
                        world,
                        "zmodload",
                        &format!("no such module {}", String::from_utf8_lossy(m.as_bytes())),
                    );
                    status = ExitStatus::FAILURE;
                }
            } else {
                state.session.modules.features.set_main_unloaded(true);
            }
            continue;
        }
        if !state.session.modules.is_loaded(canon.as_bytes()) {
            let is_autoloaded = state.session.modules.state(canon.as_bytes())
                == Some(ModuleState::Autoloaded)
                || !crate::zmodload_features::effective_autoloads_for_module(
                    state,
                    canon.as_bytes(),
                )
                .is_empty();
            if is_autoloaded {
                state.session.modules.unload(canon.as_bytes());
                continue;
            }
            if !opts.ignore_errors {
                write_builtin_stderr(
                    state,
                    world,
                    "zmodload",
                    &format!("no such module {}", String::from_utf8_lossy(m.as_bytes())),
                );
                status = ExitStatus::FAILURE;
            }
            continue;
        }
        if let Some(enabled) = current_enabled_features(state, canon.as_bytes()) {
            for feat in &enabled {
                apply_feature_disable(feat, state);
            }
        }
        state.session.modules.unload(canon.as_bytes());
        if canon.as_bytes() == b"zsh/zprof" {
            state.session.zprof = None;
        }
        if canon.as_bytes() == b"zsh/zftp" {
            crate::modules::cleanup_zftp_on_unload(state, world);
        }
        if canon.as_bytes() == b"zsh/curses" {
            state.session.zcurses = None;
        }
        if canon.as_bytes() == b"zsh/db/gdbm" {
            crate::modules::cleanup_zgdbm_on_unload(state);
        }
        state
            .session
            .modules
            .features
            .clear_enabled_features(canon.as_bytes());
    }
    Ok(status)
}

fn handle_list_loaded<W: OsWorld>(
    opts: &ZmodloadOpts,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut loaded: Vec<&[u8]> = state
        .session
        .modules
        .iter()
        .filter_map(|(name, &st)| (st == ModuleState::Loaded).then_some(name.as_bytes()))
        .collect();
    if state.session.modules.features.is_main_loaded() && !loaded.contains(&b"zsh/main".as_slice())
    {
        loaded.push(b"zsh/main");
    }
    loaded.sort_unstable();
    let mut out = Vec::new();
    for m in loaded {
        if opts.list_commands {
            out.extend_from_slice(b"zmodload ");
        }
        out.extend_from_slice(m);
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

pub(crate) fn load_single_module<W: OsWorld>(
    canon: SmallBytes,
    entry: &crate::zmodload_catalog::ModuleCatalogEntry,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if let Some(pol) = state.core.exec_policy.clone()
        && let Err(reason) = pol.check_network_module(canon.as_bytes())
    {
        state.core.last_policy_denied = Some(reason.clone());
        write_builtin_stderr(
            state,
            world,
            "zmodload",
            &format!("policy denied: {reason}"),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let mut status = ExitStatus::SUCCESS;
    let was_loaded = state.session.modules.is_loaded(canon.as_bytes());
    let mut enabled = if was_loaded {
        current_enabled_features(state, canon.as_bytes()).unwrap_or_default()
    } else {
        Vec::new()
    };
    state.session.modules.load(canon.clone());
    if canon.as_bytes() == b"zsh/zle" {
        state.seed_zle_bracketed_paste();
    }
    if canon.as_bytes() == b"zsh/complist" {
        let _ = state.ensure_zle_mut().keymaps.new_keymap("menuselect");
    }
    if canon.as_bytes() == b"zsh/zprof" {
        state.session.zprof.get_or_insert_with(Default::default);
    }
    if canon.as_bytes() == b"zsh/watch" {
        state.tie_watch_vars();
    }
    if canon.as_bytes() == b"zsh/zftp" {
        if !state.session.modules.is_loaded(b"zsh/net/tcp") {
            state.session.modules.load("zsh/net/tcp");
        }
        crate::modules::init_zftp_params(state);
    }
    if canon.as_bytes() == b"zsh/curses" {
        state.session.zcurses.get_or_insert_with(Default::default);
    }

    if let Some(all_feats) = catalog_features(entry) {
        let disabled_autoloads: Vec<ModuleFeature> = state
            .session
            .modules
            .features
            .autoload_features(canon.as_bytes())
            .map(|list| {
                list.iter()
                    .filter_map(|(f, en)| (!*en).then_some(f.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for feat in all_feats {
            if disabled_autoloads.contains(&feat) {
                apply_feature_disable(&feat, state);
                continue;
            }
            if !enabled.contains(&feat) {
                match apply_feature_enable(canon.as_bytes(), &feat, state, world)? {
                    Ok(()) => enabled.push(feat),
                    Err(code) => status = code,
                }
            }
        }
        state
            .session
            .modules
            .features
            .set_enabled_features(canon, enabled);
    }
    Ok(status)
}

/// `example` builtin provided by the `zsh/example` module.
pub(crate) fn builtin_example<W: OsWorld>(
    _args: &[SmallBytes],
    _state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    Ok(ExitStatus::SUCCESS)
}

fn handle_load<W: OsWorld>(
    opts: &ZmodloadOpts,
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut status = ExitStatus::SUCCESS;
    for m in rest {
        let canon = resolve_module_name(state, m.as_bytes());
        if canon.as_bytes() == b"zsh/main" {
            state.session.modules.features.set_main_unloaded(false);
            continue;
        }
        let Some(entry) = lookup_module(canon.as_bytes()) else {
            if !opts.silent {
                write_builtin_stderr(
                    state,
                    world,
                    "zmodload",
                    &format!("no such module: {}", String::from_utf8_lossy(m.as_bytes())),
                );
            }
            status = ExitStatus::FAILURE;
            continue;
        };
        if !opts.autoload && !is_module_available(canon.as_bytes()) {
            if !opts.silent {
                write_builtin_stderr(
                    state,
                    world,
                    "zmodload",
                    &format!("no such module: {}", String::from_utf8_lossy(m.as_bytes())),
                );
            }
            status = ExitStatus::FAILURE;
            continue;
        }
        if opts.autoload {
            state.session.modules.autoload(canon);
            continue;
        }
        let code = load_single_module(canon, entry, state, world)?;
        if !code.is_success() {
            status = code;
        }
    }
    Ok(status)
}
