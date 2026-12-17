//! Zsh `autoload` (with explicit paths, `-r`/`-R`/`-d`/`-X`/`+X`) and `functions -M` math functions.

use std::io;

use osh_core::{AliasMode, DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes, Symbol};
use osh_state::{AutoloadSpec, MathFuncSpec, ScopeKind, ShellState};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::util::{get_var_scalar, parse_int_arg, write_all_fd, write_stderr};

/// `autoload [-UzkqXdRr+] [name ...]`
pub(crate) fn builtin_autoload<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut spec = AutoloadSpec::default();
    let mut load_eager = false;
    let mut load_and_exec = false;
    let mut resolve_now = false;
    let mut resolve_strict = false;
    let mut wordcode_mode = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || (b[0] != b'-' && b[0] != b'+') {
            break;
        }
        let is_plus = b[0] == b'+';
        for &c in &b[1..] {
            match c {
                b'U' => spec.unaliased = !is_plus,
                b'z' => {
                    spec.zsh_style = !is_plus;
                    if spec.zsh_style {
                        spec.ksh_style = false;
                    }
                }
                b'k' => {
                    spec.ksh_style = !is_plus;
                    if spec.ksh_style {
                        spec.zsh_style = false;
                    }
                }
                b'q' => spec.silent = !is_plus,
                b'd' => spec.resolve_default_fpath = !is_plus,
                b'r' => resolve_now = !is_plus,
                b'R' => {
                    resolve_now = !is_plus;
                    resolve_strict = !is_plus;
                }
                b'X' => {
                    if is_plus {
                        load_eager = true;
                    } else {
                        load_and_exec = true;
                    }
                }
                b'w' => wordcode_mode = true,
                b't' | b'T' | b'M' | b'c' | b'm' | b'p' | b'C' | b'D' | b'W' | b'u' => {}
                _ => {
                    write_stderr(
                        world,
                        "autoload",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        idx += 1;
    }

    if wordcode_mode {
        return Ok(ExitStatus::SUCCESS);
    }

    let names = &args[idx..];

    // `autoload -X [dir]` inside a function body loads and executes the enclosing function.
    if load_and_exec {
        return exec_autoload_dash_x(names, &spec, state, world, host);
    }

    if names.is_empty() {
        let mut entries: Vec<(&[u8], AutoloadSpec)> = state
            .autoloads
            .iter()
            .filter_map(|(&sym, sp)| state.interner.try_resolve(sym).map(|n| (n, sp.clone())))
            .collect();
        entries.sort_unstable_by_key(|(n, _)| *n);
        let mut out = Vec::new();
        for (name, sp) in entries {
            out.extend_from_slice(name);
            out.extend_from_slice(b" () {\n\t# undefined\n\tbuiltin autoload -X");
            if sp.unaliased {
                out.push(b'U');
            }
            if sp.zsh_style {
                out.push(b'z');
            }
            if sp.ksh_style {
                out.push(b'k');
            }
            out.extend_from_slice(b"\n}\n");
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    let mut resolver: Option<FpathResolver> = None;
    for raw_arg in names {
        let raw = raw_arg.as_bytes();
        let (fn_name, explicit) = match raw.iter().rposition(|&b| b == b'/') {
            Some(slash) if slash + 1 < raw.len() => (&raw[slash + 1..], Some(raw)),
            _ => (raw, None),
        };
        let sym = state.intern(fn_name);
        let mut entry_spec = spec.clone();

        if let Some(exp) = explicit {
            entry_spec.explicit_path = Some(absolutize_path(world, exp));
        } else if resolve_now {
            let fpath_resolver = resolver.get_or_insert_with(|| {
                let dirs = collect_fpath(state);
                if names.len() > 1 {
                    FpathResolver::Indexed(FpathIndex::build(world, dirs))
                } else {
                    FpathResolver::Linear(dirs)
                }
            });
            if let Some(path) = fpath_resolver.resolve(world, fn_name) {
                entry_spec.explicit_path = Some(absolutize_path(world, path.as_bytes()));
            } else if resolve_strict {
                if !spec.silent {
                    write_stderr(
                        world,
                        &String::from_utf8_lossy(fn_name),
                        "function definition file not found",
                    );
                }
                status = ExitStatus::FAILURE;
                continue;
            }
        } else if let Some(prev) = state.autoloads.get(sym)
            && prev.explicit_path.is_some()
        {
            entry_spec.explicit_path = prev.explicit_path.clone();
            entry_spec.resolve_default_fpath |= prev.resolve_default_fpath;
        }

        if load_eager {
            if !eager_load_autoload(fn_name, sym, &entry_spec, state, world, host)? {
                if !spec.silent {
                    write_stderr(
                        world,
                        "autoload",
                        &format!(
                            "function definition file not found: {}",
                            String::from_utf8_lossy(fn_name)
                        ),
                    );
                }
                status = ExitStatus::FAILURE;
            }
        } else {
            state.autoloads.register(sym, entry_spec);
        }
    }
    Ok(status)
}

fn exec_autoload_dash_x<W: OsWorld>(
    dir_args: &[SmallBytes],
    spec: &AutoloadSpec,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let fn_info = state
        .scopes
        .frames
        .iter()
        .rev()
        .find_map(|f| match &f.kind {
            ScopeKind::Function {
                name, positional, ..
            } => state
                .interner
                .try_resolve(*name)
                .map(|n| (*name, n.to_vec(), positional.clone())),
            _ => None,
        });
    let Some((sym, fn_name, positional)) = fn_info else {
        write_stderr(world, "autoload", "not inside a function");
        return Ok(ExitStatus::FAILURE);
    };
    let mut load_spec = spec.clone();
    if let Some(dir_arg) = dir_args.first() {
        let mut full = dir_arg.as_bytes().to_vec();
        if !full.ends_with(b"/") {
            full.push(b'/');
        }
        full.extend_from_slice(&fn_name);
        load_spec.explicit_path = Some(absolutize_path(world, &full));
    }
    if !eager_load_autoload(&fn_name, sym, &load_spec, state, world, host)? {
        if !spec.silent {
            write_stderr(
                world,
                &String::from_utf8_lossy(&fn_name),
                "function definition file not found",
            );
        }
        return Ok(ExitStatus::FAILURE);
    }
    let mut invoke = fn_name;
    for arg in &positional {
        invoke.push(b' ');
        invoke.push(b'\'');
        for &b in arg.as_bytes() {
            if b == b'\'' {
                invoke.extend_from_slice(b"'\\''");
            } else {
                invoke.push(b);
            }
        }
        invoke.push(b'\'');
    }
    let dialect = state.policy.dialect;
    host.eval_bytes(state, world, dialect, &invoke)
}

/// Eagerly loads an autoloaded function into `state.functions`, preserving its source path.
pub(crate) fn eager_load_autoload<W: OsWorld>(
    fn_name: &[u8],
    sym: Symbol,
    spec: &AutoloadSpec,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<bool, VmError> {
    let found = if let Some(ref exp) = spec.explicit_path {
        if let Some(pair) = read_file_exact(world, exp.as_bytes()) {
            Some(pair)
        } else if spec.resolve_default_fpath {
            let dirs = collect_fpath(state);
            find_fpath_file_with_path(world, &dirs, fn_name)
        } else {
            None
        }
    } else {
        let dirs = collect_fpath(state);
        find_fpath_file_with_path(world, &dirs, fn_name)
    };
    let Some((raw_path, body)) = found else {
        return Ok(false);
    };
    let abs_path = absolutize_path(world, raw_path.as_bytes());
    let mut def = Vec::with_capacity(fn_name.len() + body.len() + 20);
    def.extend_from_slice(fn_name);
    def.extend_from_slice(b" () {\n");
    def.extend_from_slice(&body);
    if !body.ends_with(b"\n") {
        def.push(b'\n');
    }
    def.extend_from_slice(b"}\n");

    let saved_alias = state.syntax.alias_mode;
    let saved_comments = state.syntax.interactive_comments;
    let saved_src = state.current_source_file.clone();
    if spec.unaliased {
        state.syntax.alias_mode = AliasMode::Disabled;
    }
    state.syntax.interactive_comments = true;
    state.current_source_file = Some(abs_path.clone());
    let eval_res = host.eval_bytes(state, world, DialectId::Zsh, &def);
    state.syntax.alias_mode = saved_alias;
    state.syntax.interactive_comments = saved_comments;
    state.current_source_file = saved_src;
    let _ = eval_res?;
    let _ = state.functions_mut().set_source(sym, Some(abs_path), 1);
    state.autoloads.remove(sym);
    Ok(true)
}

/// Handles `functions -M [-s] name [min [max [shellfunc]]]` and `functions +M [name ...]`.
pub(crate) fn handle_functions_math<W: OsWorld>(
    rest: &[SmallBytes],
    remove: bool,
    string_arg: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if remove {
        if rest.is_empty() {
            let mut keys: Vec<&SmallBytes> = state.math_funcs.keys().collect();
            keys.sort();
            let mut out = Vec::new();
            for k in keys {
                out.extend_from_slice(k.as_bytes());
                out.push(b'\n');
            }
            write_all_fd(world, Fd::STDOUT, &out)?;
        } else {
            for name in rest {
                state.math_funcs.remove(name);
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }
    if rest.is_empty() {
        let mut items: Vec<(&SmallBytes, &MathFuncSpec)> = state.math_funcs.iter().collect();
        items.sort_by_key(|(k, _)| *k);
        let mut out = Vec::new();
        for (k, sp) in items {
            let max_s = sp.max_args.map_or(-1i64, i64::from);
            let flag = if sp.string_arg { "-Ms" } else { "-M" };
            let line = format!(
                "functions {flag} {} {} {} {}\n",
                String::from_utf8_lossy(k.as_bytes()),
                sp.min_args,
                max_s,
                String::from_utf8_lossy(sp.shell_func.as_bytes())
            );
            out.extend_from_slice(line.as_bytes());
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }
    let name = rest[0].clone();
    let min_args = rest
        .get(1)
        .and_then(|s| parse_int_arg(s.as_bytes()))
        .map_or(0, |n| n.max(0) as u32);
    let max_args = match rest.get(2).and_then(|s| parse_int_arg(s.as_bytes())) {
        Some(n) if n < 0 => None,
        Some(n) => Some(n as u32),
        None => {
            if rest.get(1).is_some() {
                Some(min_args)
            } else {
                None
            }
        }
    };
    let shell_func = rest.get(3).cloned().unwrap_or_else(|| name.clone());
    state.math_funcs.insert(
        name,
        MathFuncSpec {
            min_args,
            max_args,
            shell_func,
            string_arg,
        },
    );
    Ok(ExitStatus::SUCCESS)
}

fn collect_fpath(state: &ShellState) -> Vec<SmallBytes> {
    if let Some(sym) = state.interner.lookup(b"fpath")
        && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
        && let Some(ref val) = slot.value
    {
        let elems = val.as_slice_elements();
        if !elems.is_empty() {
            return elems;
        }
    }
    if let Some(fp) = get_var_scalar(state, b"FPATH") {
        let elems: Vec<SmallBytes> = fp
            .as_bytes()
            .split(|&b| b == b':')
            .filter(|d| !d.is_empty())
            .map(SmallBytes::from_slice)
            .collect();
        if !elems.is_empty() {
            return elems;
        }
    }
    state.fpath.clone()
}

fn read_file_exact<W: OsWorld>(world: &mut W, path: &[u8]) -> Option<(SmallBytes, Vec<u8>)> {
    let nfb = NulFreeBytes::new(path).ok()?;
    if !world.stat(&nfb).is_ok_and(|m| m.is_file) {
        return None;
    }
    let fd = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0).ok()?;
    let mut content = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => content.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        }
    }
    let _ = world.close_fd(fd);
    Some((SmallBytes::from_slice(path), content))
}

enum FpathResolver {
    Linear(Vec<SmallBytes>),
    Indexed(FpathIndex),
}

impl FpathResolver {
    fn resolve<W: OsWorld>(&self, world: &W, name: &[u8]) -> Option<SmallBytes> {
        match self {
            Self::Linear(dirs) => find_fpath_path(world, dirs, name),
            Self::Indexed(index) => index.resolve(world, name),
        }
    }
}

struct FpathIndex {
    dirs: Vec<SmallBytes>,
    first_hit: FxHashMap<SmallBytes, usize>,
    unlisted_dirs: Vec<usize>,
}

impl FpathIndex {
    fn build<W: OsWorld>(world: &W, dirs: Vec<SmallBytes>) -> Self {
        let mut first_hit = FxHashMap::default();
        let mut unlisted_dirs = Vec::new();
        for (dir_idx, dir) in dirs.iter().enumerate() {
            if dir.is_empty() {
                unlisted_dirs.push(dir_idx);
                continue;
            }
            let Ok(nfb) = NulFreeBytes::new(dir.as_bytes()) else {
                continue;
            };
            match world.read_dir(&nfb) {
                Ok(entries) => {
                    for entry in entries {
                        if !entry.is_dir {
                            first_hit.entry(entry.name).or_insert(dir_idx);
                        }
                    }
                }
                Err(err) => {
                    let kind = err.to_io_error().kind();
                    if !matches!(kind, io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) {
                        unlisted_dirs.push(dir_idx);
                    }
                }
            }
        }
        Self {
            dirs,
            first_hit,
            unlisted_dirs,
        }
    }

    fn resolve<W: OsWorld>(&self, world: &W, name: &[u8]) -> Option<SmallBytes> {
        if let Some(&dir_idx) = self.first_hit.get(name) {
            for &u_idx in &self.unlisted_dirs {
                if u_idx >= dir_idx {
                    break;
                }
                if let Some(found) = stat_fpath_candidate(world, self.dirs[u_idx].as_bytes(), name)
                {
                    return Some(found);
                }
            }
            if let Some(found) = stat_fpath_candidate(world, self.dirs[dir_idx].as_bytes(), name) {
                return Some(found);
            }
            return find_fpath_path(world, &self.dirs[dir_idx + 1..], name);
        }
        for &u_idx in &self.unlisted_dirs {
            if let Some(found) = stat_fpath_candidate(world, self.dirs[u_idx].as_bytes(), name) {
                return Some(found);
            }
        }
        None
    }
}

fn join_fpath(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(dir.len() + 1 + name.len());
    path.extend_from_slice(dir);
    if !path.ends_with(b"/") {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

fn stat_fpath_candidate<W: OsWorld>(world: &W, dir: &[u8], name: &[u8]) -> Option<SmallBytes> {
    let nfb = NulFreeBytes::new(join_fpath(dir, name)).ok()?;
    world
        .stat(&nfb)
        .is_ok_and(|m| m.is_file)
        .then(|| SmallBytes::from_slice(nfb.as_bytes()))
}

fn find_fpath_path<W: OsWorld>(world: &W, dirs: &[SmallBytes], name: &[u8]) -> Option<SmallBytes> {
    dirs.iter()
        .find_map(|dir| stat_fpath_candidate(world, dir.as_bytes(), name))
}

fn find_fpath_file_with_path<W: OsWorld>(
    world: &mut W,
    dirs: &[SmallBytes],
    name: &[u8],
) -> Option<(SmallBytes, Vec<u8>)> {
    for dir in dirs {
        let path = join_fpath(dir.as_bytes(), name);
        if let Some(found) = read_file_exact(world, &path) {
            return Some(found);
        }
    }
    None
}

fn absolutize_path<W: OsWorld>(world: &W, raw: &[u8]) -> SmallBytes {
    let full = if raw.starts_with(b"/") {
        raw.to_vec()
    } else {
        let mut cwd = world
            .getcwd()
            .map(|c| c.as_bytes().to_vec())
            .unwrap_or_else(|_| b"/".to_vec());
        if !cwd.ends_with(b"/") {
            cwd.push(b'/');
        }
        cwd.extend_from_slice(raw);
        cwd
    };
    let mut comps: Vec<&[u8]> = Vec::new();
    for seg in full.split(|&b| b == b'/') {
        match seg {
            b"" | b"." => {}
            b".." => {
                comps.pop();
            }
            other => comps.push(other),
        }
    }
    let mut out = Vec::new();
    if comps.is_empty() {
        out.push(b'/');
    } else {
        for c in comps {
            out.push(b'/');
            out.extend_from_slice(c);
        }
    }
    SmallBytes::from(out)
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, SmallBytes};
    use osh_state::ShellState;
    use osh_sys::MockWorld;
    use osh_vm::NoopEvalHost;

    use super::builtin_autoload;

    fn sb(list: &[&str]) -> Vec<SmallBytes> {
        list.iter().map(|&s| SmallBytes::from(s)).collect()
    }

    fn registered_path(state: &ShellState, name: &[u8]) -> Option<SmallBytes> {
        let sym = state.interner.lookup(name)?;
        state.autoloads.get(sym)?.explicit_path.clone()
    }

    #[test]
    fn autoload_resolve_now_multi_name_respects_fpath_precedence_and_symlinks() {
        let mut world = MockWorld::new();
        world.add_file("/fp1/shared", b"print first\n".to_vec());
        world.add_file("/fp2/shared", b"print second\n".to_vec());
        world.add_file("/fp2/second_only", b"print second_only\n".to_vec());
        world.add_dir("/fp1/dir_shadow");
        world.add_file("/fp2/dir_shadow", b"print file_wins\n".to_vec());
        world.add_file("/targets/real_fn", b"print sym\n".to_vec());
        world.add_symlink("/fp1/sym_ok", "/targets/real_fn");
        world.add_symlink("/fp1/broken_shadow", "/targets/does_not_exist");
        world.add_file("/fp2/broken_shadow", b"print fallback\n".to_vec());

        let mut state = ShellState::new(DialectId::Zsh, false);
        state.fpath = sb(&["/missing_dir", "/fp1", "/fp2"]);
        let mut host = NoopEvalHost;

        let status = builtin_autoload(
            &sb(&[
                "-Uzr",
                "shared",
                "second_only",
                "dir_shadow",
                "sym_ok",
                "broken_shadow",
                "absent",
            ]),
            &mut state,
            &mut world,
            &mut host,
        )
        .expect("autoload -Uzr should not error");

        assert_eq!(status, ExitStatus::SUCCESS);
        assert_eq!(
            registered_path(&state, b"shared"),
            Some(SmallBytes::from("/fp1/shared")),
            "earlier fpath directory must win"
        );
        assert_eq!(
            registered_path(&state, b"second_only"),
            Some(SmallBytes::from("/fp2/second_only")),
            "later fpath directory must resolve unique entry"
        );
        assert_eq!(
            registered_path(&state, b"dir_shadow"),
            Some(SmallBytes::from("/fp2/dir_shadow")),
            "directory entry in earlier fpath dir must not shadow file in later dir"
        );
        assert_eq!(
            registered_path(&state, b"sym_ok"),
            Some(SmallBytes::from("/fp1/sym_ok")),
            "symlink to regular file must resolve"
        );
        assert_eq!(
            registered_path(&state, b"broken_shadow"),
            Some(SmallBytes::from("/fp2/broken_shadow")),
            "broken symlink in earlier fpath dir must fall through to later dir"
        );
        assert_eq!(
            registered_path(&state, b"absent"),
            None,
            "missing function under -r remains unresolved"
        );
    }

    #[test]
    fn autoload_resolve_strict_multi_name_reports_missing_and_registers_found() {
        let mut world = MockWorld::new();
        world.add_file("/fp1/present", b"print ok\n".to_vec());

        let mut state = ShellState::new(DialectId::Zsh, false);
        state.fpath = sb(&["/fp1"]);
        let mut host = NoopEvalHost;

        let status = builtin_autoload(
            &sb(&["-UzR", "present", "missing_fn"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .expect("autoload -UzR should not error");

        assert_eq!(status, ExitStatus::FAILURE);
        assert_eq!(
            registered_path(&state, b"present"),
            Some(SmallBytes::from("/fp1/present")),
            "found function must still be registered under -R"
        );
        assert!(
            state
                .interner
                .lookup(b"missing_fn")
                .and_then(|sym| state.autoloads.get(sym))
                .is_none(),
            "missing function must not be registered under -R"
        );
        assert!(
            String::from_utf8_lossy(world.stderr_bytes()).contains("missing_fn"),
            "missing function under -R must emit stderr diagnostic"
        );
    }
}
