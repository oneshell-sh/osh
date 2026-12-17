//! `zsh/stat` (`zstat` / `stat`) builtin.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::{FileMeta, OsWorld};
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::modules::datetime::format_epoch_utc;
use crate::util::{is_valid_ident, write_all_fd, write_stderr};

/// Canonical Zsh `zsh/stat` field names in standard positional order.
const STAT_FIELDS: &[&str] = &[
    "device", "inode", "mode", "nlink", "uid", "gid", "rdev", "size", "atime", "mtime", "ctime",
    "blksize", "blocks", "link",
];

#[derive(Default)]
struct ZStatOpts {
    hash_var: Option<SmallBytes>,
    array_var: Option<SmallBytes>,
    show_filename: Option<bool>,
    show_field_names: Option<bool>,
    lstat: bool,
    octal_mode: bool,
    string_fmt: bool,
    time_fmt: Option<SmallBytes>,
    fields: Vec<&'static str>,
}

/// `zstat` / `stat [-H hash] [-A arr] [-nN] [-L] [-orstTg] [-F fmt] [+field...] file...`
pub(crate) fn builtin_zstat<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut opts = ZStatOpts::default();
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if let Some(field_spec) = b.strip_prefix(b"+") {
            let Some(canonical) = resolve_stat_field(field_spec) else {
                write_stderr(
                    world,
                    "zstat",
                    &format!("no such element: {}", String::from_utf8_lossy(field_spec)),
                );
                return Ok(ExitStatus::FAILURE);
            };
            opts.fields.push(canonical);
            idx += 1;
            continue;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'n' => opts.show_filename = Some(true),
                b'N' => opts.show_filename = Some(false),
                b'L' => opts.lstat = true,
                b'o' => opts.octal_mode = true,
                b'r' => opts.string_fmt = false,
                b's' => opts.string_fmt = true,
                b't' => opts.show_field_names = Some(true),
                b'T' => opts.show_field_names = Some(false),
                b'g' => {}
                b'H' => {
                    let Some(var) = take_opt_val(args, idx, b, ci, &mut consumed_next) else {
                        write_stderr(world, "zstat", "option requires an argument: -H");
                        return Ok(ExitStatus::FAILURE);
                    };
                    opts.hash_var = Some(var);
                    break;
                }
                b'A' => {
                    let Some(var) = take_opt_val(args, idx, b, ci, &mut consumed_next) else {
                        write_stderr(world, "zstat", "option requires an argument: -A");
                        return Ok(ExitStatus::FAILURE);
                    };
                    opts.array_var = Some(var);
                    break;
                }
                b'F' => {
                    let Some(fmt) = take_opt_val(args, idx, b, ci, &mut consumed_next) else {
                        write_stderr(world, "zstat", "option requires an argument: -F");
                        return Ok(ExitStatus::FAILURE);
                    };
                    opts.time_fmt = Some(fmt);
                    break;
                }
                _ => {
                    write_stderr(
                        world,
                        "zstat",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let files = &args[idx..];
    if files.is_empty() {
        write_stderr(world, "zstat", "no files given");
        return Ok(ExitStatus::FAILURE);
    }

    let selected: &[&'static str] = if opts.fields.is_empty() {
        STAT_FIELDS
    } else {
        &opts.fields
    };

    if let Some(ref hash_name) = opts.hash_var {
        if !is_valid_ident(hash_name.as_bytes()) {
            write_stderr(world, "zstat", "invalid hash parameter name");
            return Ok(ExitStatus::FAILURE);
        }
        let meta = match stat_one(world, files[0].as_bytes(), opts.lstat) {
            Ok(m) => m,
            Err(msg) => {
                write_stderr(world, "zstat", &msg);
                return Ok(ExitStatus::FAILURE);
            }
        };
        let mut map = FxHashMap::default();
        for &field in selected {
            let val = format_stat_field(field, &meta, &opts);
            map.insert(SmallBytes::from(field), SmallBytes::from(val));
        }
        let sym = state.intern(hash_name.as_bytes());
        let policy = state.policy.clone();
        state.scopes.set_var(
            sym,
            Value::AssocArray(Box::new(map)),
            AssignScope::Default,
            &policy,
        )?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut arr_out: Vec<SmallBytes> = Vec::new();
    let mut text_out: Vec<u8> = Vec::new();
    let show_names = opts.show_field_names.unwrap_or(selected.len() > 1);
    let show_file = opts.show_filename.unwrap_or(files.len() > 1);
    let mut status = ExitStatus::SUCCESS;

    for file in files {
        let meta = match stat_one(world, file.as_bytes(), opts.lstat) {
            Ok(m) => m,
            Err(msg) => {
                write_stderr(world, "zstat", &msg);
                status = ExitStatus::FAILURE;
                continue;
            }
        };
        if opts.array_var.is_some() {
            if show_file {
                arr_out.push(file.clone());
            }
            for &field in selected {
                arr_out.push(SmallBytes::from(format_stat_field(field, &meta, &opts)));
            }
        } else {
            for &field in selected {
                let val = format_stat_field(field, &meta, &opts);
                if show_file {
                    text_out.extend_from_slice(file.as_bytes());
                    text_out.push(b' ');
                }
                if show_names {
                    text_out.extend_from_slice(format!("{field:<8}").as_bytes());
                }
                text_out.extend_from_slice(val.as_bytes());
                text_out.push(b'\n');
            }
        }
    }

    if let Some(ref arr_name) = opts.array_var {
        if !is_valid_ident(arr_name.as_bytes()) {
            write_stderr(world, "zstat", "invalid array parameter name");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(arr_name.as_bytes());
        let is_assoc = state
            .scopes
            .get(sym, state.policy.scope_mode)
            .is_some_and(|slot| {
                slot.flags.contains(osh_state::VarFlags::ASSOC)
                    || matches!(slot.value, Some(Value::AssocArray(_)))
            });
        let value = if is_assoc {
            let mut map = FxHashMap::default();
            let mut iter = arr_out.into_iter();
            while let Some(k) = iter.next() {
                let v = iter.next().unwrap_or_default();
                map.insert(k, v);
            }
            Value::AssocArray(Box::new(map))
        } else {
            Value::DenseArray(arr_out)
        };
        let policy = state.policy.clone();
        state
            .scopes
            .set_var(sym, value, AssignScope::Default, &policy)?;
    } else if !text_out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &text_out)?;
    }
    Ok(status)
}

fn take_opt_val(
    args: &[SmallBytes],
    idx: usize,
    b: &[u8],
    ci: usize,
    consumed_next: &mut bool,
) -> Option<SmallBytes> {
    if ci + 1 < b.len() {
        Some(SmallBytes::from_slice(&b[ci + 1..]))
    } else if let Some(next) = args.get(idx + 1) {
        *consumed_next = true;
        Some(next.clone())
    } else {
        None
    }
}

fn resolve_stat_field(raw: &[u8]) -> Option<&'static str> {
    let s = std::str::from_utf8(raw).ok()?;
    if let Ok(idx) = s.parse::<usize>() {
        return STAT_FIELDS.get(idx).copied();
    }
    let lower = s.to_ascii_lowercase();
    STAT_FIELDS.iter().copied().find(|n| n.starts_with(&lower))
}

fn stat_one<W: OsWorld>(world: &W, path: &[u8], lstat: bool) -> Result<FileMeta, String> {
    let nfb = NulFreeBytes::new(path).map_err(|_| "invalid path".to_owned())?;
    let res = if lstat {
        world.lstat(&nfb)
    } else {
        world.stat(&nfb)
    };
    res.map_err(|err| format!("{}: {err}", String::from_utf8_lossy(path)))
}

fn format_stat_field(field: &str, meta: &FileMeta, opts: &ZStatOpts) -> String {
    match field {
        "device" => meta.dev.to_string(),
        "inode" => meta.ino.to_string(),
        "mode" => {
            if opts.octal_mode {
                format!("{:06o}", meta.mode)
            } else {
                meta.mode.to_string()
            }
        }
        "nlink" => meta.nlink.to_string(),
        "uid" => meta.uid.to_string(),
        "gid" => meta.gid.to_string(),
        "rdev" => "0".to_owned(),
        "size" => meta.size.to_string(),
        "atime" => format_stat_time(meta.atime_sec, opts),
        "mtime" => format_stat_time(meta.mtime_sec, opts),
        "ctime" => format_stat_time(meta.ctime_sec, opts),
        "blksize" => "4096".to_owned(),
        "blocks" => meta.size.div_ceil(512).to_string(),
        _ => String::new(),
    }
}

fn format_stat_time(sec: i64, opts: &ZStatOpts) -> String {
    if let Some(ref fmt) = opts.time_fmt {
        return format_epoch_utc(fmt.as_bytes(), sec);
    }
    if opts.string_fmt {
        return format_epoch_utc(b"%a %b %e %H:%M:%S %Y", sec);
    }
    sec.to_string()
}
