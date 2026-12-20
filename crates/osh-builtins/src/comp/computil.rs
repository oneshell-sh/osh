//! `zsh/computil` builtins: `comptags`, `comptry`, `compgroups`, `compdescribe`, and `compfiles`.

use std::path::Path;

use osh_core::{ExitStatus, SmallBytes};
use osh_pattern::{Pattern, PatternOpts, compile_pattern_bytes, escape_pattern_bytes};
use osh_state::comp_state::{CompDescribeGroup, CompDescribeState, CompTagsFrame};
use osh_state::{ScopeKind, ShellState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use super::{read_comp_array, read_comp_int, read_comp_scalar, set_comp_array, set_comp_scalar};

fn current_func_depth(state: &ShellState) -> usize {
    state
        .core
        .scopes
        .frames
        .iter()
        .filter(|f| matches!(f.kind, ScopeKind::Function { .. }))
        .count()
}

/// `comptags -i|-N|-T|-R|-A|-C|-P|-S ...`
pub(crate) fn builtin_comptags<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !state.completion_ref().is_some_and(|c| c.session.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let Some(first) = args.first().map(SmallBytes::as_bytes) else {
        return Ok(ExitStatus::FAILURE);
    };
    let rest = &args[1..];
    let fn_depth = current_func_depth(state);
    let prev_level = first.ends_with(b"-");
    let target_level = fn_depth.saturating_sub(if prev_level { 2 } else { 1 });
    let sess = &mut state.ensure_completion_mut().session;
    // Automatically prune stale tag frames left behind by returned child functions (e.g. `_wanted`).
    sess.tags_stack.retain(|f| f.level <= target_level);

    match first {
        b"-i" | b"-i1" | b"-i-" => {
            let ctx = rest.first().cloned().unwrap_or_default();
            let offered = rest.get(1..).map_or_else(Vec::new, |s| s.to_vec());
            sess.tags_stack.retain(|f| f.level < target_level);
            sess.tags_stack.push(CompTagsFrame {
                level: target_level,
                context: ctx,
                offered,
                ..CompTagsFrame::default()
            });
            Ok(ExitStatus::SUCCESS)
        }
        b"-N" | b"-N1" | b"-N-" => {
            let Some(frame) = sess.tags_stack.last_mut() else {
                return Ok(ExitStatus::FAILURE);
            };
            let next_idx = match frame.current_set {
                None => 0,
                Some(cur) => {
                    // Mark tags from `cur` as used, then advance to `cur + 1`.
                    if let Some(set) = frame.sets.get(cur) {
                        for (tag, _) in set {
                            if !frame.used_tags.contains(tag) {
                                frame.used_tags.push(tag.clone());
                            }
                        }
                    }
                    cur + 1
                }
            };
            if next_idx < frame.sets.len() {
                frame.current_set = Some(next_idx);
                frame.label_cursors.clear();
                Ok(ExitStatus::SUCCESS)
            } else {
                sess.tags_stack.pop();
                Ok(ExitStatus::FAILURE)
            }
        }
        b"-T" | b"-T1" | b"-T-" => {
            let has_any = sess.tags_stack.last().is_some_and(|f| !f.sets.is_empty());
            Ok(if has_any {
                ExitStatus::SUCCESS
            } else {
                ExitStatus::FAILURE
            })
        }
        b"-R" => {
            let Some(tag) = rest.first() else {
                return Ok(ExitStatus::FAILURE);
            };
            let matched = sess.tags_stack.last().is_some_and(|frame| {
                let idx = frame.current_set.unwrap_or(0);
                frame
                    .sets
                    .get(idx)
                    .is_some_and(|set| set.iter().any(|(t, _)| t == tag))
            });
            Ok(if matched {
                ExitStatus::SUCCESS
            } else {
                ExitStatus::FAILURE
            })
        }
        b"-A" | b"-A1" | b"-A-" => {
            // `comptags -A <tag> <curtag_var> <spec_var>`
            let (Some(tag), Some(curtag_var), Some(spec_var)) =
                (rest.first(), rest.get(1), rest.get(2))
            else {
                return Ok(ExitStatus::FAILURE);
            };
            let matching_specs: Vec<(SmallBytes, SmallBytes)> = sess
                .tags_stack
                .last()
                .and_then(|f| f.sets.get(f.current_set.unwrap_or(0)))
                .map(|set| set.iter().filter(|(t, _)| t == tag).cloned().collect())
                .unwrap_or_default();

            let next_pair = sess.tags_stack.last_mut().and_then(|frame| {
                let cursor = frame.label_cursors.entry(tag.clone()).or_insert(0);
                let idx = *cursor;
                if idx < matching_specs.len() {
                    *cursor = idx + 1;
                    Some(matching_specs[idx].clone())
                } else {
                    *cursor = 0;
                    None
                }
            });
            if let Some((base_tag, full_spec)) = next_pair {
                // `spec` is `<label>:<desc>` if label was given, else just `<tag>`.
                let curtag_val = match full_spec.as_bytes().iter().position(|&b| b == b':') {
                    Some(colon) => SmallBytes::from_slice(&full_spec.as_bytes()[..colon]),
                    None => base_tag,
                };
                set_comp_scalar(state, curtag_var.as_bytes(), curtag_val);
                set_comp_scalar(state, spec_var.as_bytes(), full_spec);
                Ok(ExitStatus::SUCCESS)
            } else {
                Ok(ExitStatus::FAILURE)
            }
        }
        b"-C" => {
            if let Some(var) = rest.first() {
                let ctx = sess
                    .tags_stack
                    .last()
                    .map_or_else(SmallBytes::empty, |f| f.context.clone());
                set_comp_scalar(state, var.as_bytes(), ctx);
            }
            Ok(ExitStatus::SUCCESS)
        }
        _ => Ok(ExitStatus::FAILURE),
    }
}

/// `comptry [-m] <tag_spec>...`
pub(crate) fn builtin_comptry<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !state.completion_ref().is_some_and(|c| c.session.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let fn_depth = current_func_depth(state);
    let target_level = fn_depth.saturating_sub(1);
    let sess = &mut state.ensure_completion_mut().session;
    sess.tags_stack.retain(|f| f.level <= target_level);
    let Some(frame) = sess.tags_stack.last_mut() else {
        return Ok(ExitStatus::FAILURE);
    };
    let (pattern_mode, specs) = if args.first().is_some_and(|a| a.as_bytes() == b"-m") {
        (true, &args[1..])
    } else {
        (false, args)
    };

    let already_placed: Vec<SmallBytes> = frame
        .sets
        .iter()
        .flat_map(|s| s.iter().map(|(base, _)| base.clone()))
        .collect();
    let mut set: Vec<(SmallBytes, SmallBytes)> = Vec::new();
    for raw_spec in specs {
        let tokens: Vec<SmallBytes> = if pattern_mode {
            split_comptry_tokens(raw_spec.as_bytes())
        } else {
            vec![raw_spec.clone()]
        };
        for spec in &tokens {
            let bytes = spec.as_bytes();
            let (base_pat, label_tail) = match bytes.iter().position(|&b| b == b':') {
                Some(c) => (&bytes[..c], Some(&bytes[c + 1..])),
                None => (bytes, None),
            };
            if pattern_mode {
                let opts = PatternOpts {
                    extended_glob: true,
                    ..PatternOpts::default()
                };
                let compiled = compile_pattern_bytes(base_pat, opts);
                for offered in &frame.offered {
                    if already_placed.contains(offered) || set.iter().any(|(b, _)| b == offered) {
                        continue;
                    }
                    if compiled.is_match(offered.as_bytes()) {
                        let full = match label_tail {
                            Some(tail) => SmallBytes::from_slice(tail),
                            None => offered.clone(),
                        };
                        set.push((offered.clone(), full));
                    }
                }
            } else if frame.offered.iter().any(|o| o.as_bytes() == base_pat) {
                let base = SmallBytes::from_slice(base_pat);
                if already_placed.contains(&base) || set.iter().any(|(b, _)| b == &base) {
                    continue;
                }
                let full = match label_tail {
                    Some(tail) => SmallBytes::from_slice(tail),
                    None => base.clone(),
                };
                set.push((base, full));
            }
        }
    }
    if !set.is_empty() {
        frame.sets.push(set);
    }
    Ok(ExitStatus::SUCCESS)
}

/// Splits a `comptry -m` specification string on unescaped ASCII whitespace
/// (e.g. `'(|*-)argument-* (|*-)option[-+]* values'` -> 3 patterns).
fn split_comptry_tokens(bytes: &[u8]) -> Vec<SmallBytes> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            cur.push(bytes[i]);
            cur.push(bytes[i + 1]);
            i += 2;
        } else if bytes[i].is_ascii_whitespace() {
            if !cur.is_empty() {
                out.push(SmallBytes::from(std::mem::take(&mut cur)));
            }
            i += 1;
        } else {
            cur.push(bytes[i]);
            i += 1;
        }
    }
    if !cur.is_empty() {
        out.push(SmallBytes::from(cur));
    }
    out
}

/// `compgroups <group_spec>...`
pub(crate) fn builtin_compgroups<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !state.completion_ref().is_some_and(|c| c.session.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let sess = &mut state.ensure_completion_mut().session;
    for arg in args {
        if !sess.group_order.contains(arg) {
            sess.group_order.push(arg.clone());
        }
    }
    Ok(ExitStatus::SUCCESS)
}

/// `compdescribe -i/-I ... | -g <csl2> <args_arr> <matches_arr> <disp_arr>`
pub(crate) fn builtin_compdescribe<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !state.completion_ref().is_some_and(|c| c.session.active) {
        return Ok(ExitStatus::FAILURE);
    }
    let Some(mode) = args.first().map(SmallBytes::as_bytes) else {
        return Ok(ExitStatus::FAILURE);
    };
    let rest = &args[1..];
    match mode {
        b"-i" | b"-I" => {
            // `-I <hide> <mlen> <sep> <expl_var> [-g] <darr> [<marr>] [opts...] [-- ...]`
            // `-i <hide> <mlen> <darr> [<marr>] [opts...] [-- ...]`
            let show_desc = mode == b"-I";
            let sep = if show_desc {
                rest.get(2)
                    .cloned()
                    .unwrap_or_else(|| SmallBytes::from("-- "))
            } else {
                SmallBytes::empty()
            };
            let columns = read_comp_int(state, b"COLUMNS").max(5) as usize;
            let max_line_cols = columns.saturating_sub(4);
            let expl_args = if show_desc {
                rest.get(3)
                    .map(|var| read_comp_array(state, var.as_bytes()))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let after_hdr = if show_desc {
                // Skip hide, mlen, sep, expl_var, and optional `-g` grouping flag.
                let mut i = 4usize.min(rest.len());
                while i < rest.len() {
                    let b = rest[i].as_bytes();
                    if b == b"-g" {
                        i += 1;
                    } else if b == b"--" {
                        i += 1;
                        break;
                    } else {
                        break;
                    }
                }
                &rest[i.min(rest.len())..]
            } else {
                rest.get(2..).unwrap_or(&[])
            };

            let mut groups = Vec::new();
            let mut idx = 0usize;
            while idx < after_hdr.len() {
                if after_hdr[idx].as_bytes() == b"--" {
                    idx += 1;
                    continue;
                }
                let darr_name = &after_hdr[idx];
                idx += 1;
                let mut marr_name: Option<SmallBytes> = None;
                let mut extra_opts: Vec<SmallBytes> = Vec::new();
                while idx < after_hdr.len() && after_hdr[idx].as_bytes() != b"--" {
                    let tok = &after_hdr[idx];
                    if tok.as_bytes().starts_with(b"-") {
                        let tb = tok.as_bytes();
                        extra_opts.push(tok.clone());
                        idx += 1;
                        let takes_arg = tb.len() == 2
                            && matches!(
                                tb[1],
                                b'J' | b'V'
                                    | b'X'
                                    | b'x'
                                    | b'P'
                                    | b'S'
                                    | b'p'
                                    | b's'
                                    | b'i'
                                    | b'I'
                                    | b'd'
                                    | b'F'
                                    | b'W'
                                    | b'M'
                                    | b'O'
                                    | b'A'
                                    | b'D'
                                    | b'r'
                                    | b'R'
                                    | b'E'
                                    | b'o'
                            );
                        if takes_arg && idx < after_hdr.len() && after_hdr[idx].as_bytes() != b"--"
                        {
                            extra_opts.push(after_hdr[idx].clone());
                            idx += 1;
                        }
                    } else if marr_name.is_none() {
                        marr_name = Some(tok.clone());
                        idx += 1;
                    } else {
                        extra_opts.push(tok.clone());
                        idx += 1;
                    }
                }
                let d_items = read_comp_array(state, darr_name.as_bytes());
                let m_items = marr_name
                    .as_ref()
                    .map(|n| read_comp_array(state, n.as_bytes()))
                    .unwrap_or_default();

                let mut matches = Vec::new();
                let mut displays = Vec::new();
                let mut has_desc = false;
                let mut parsed_pairs: Vec<(SmallBytes, Option<SmallBytes>)> = Vec::new();
                let mut max_w = 0usize;

                for (pos, raw_d) in d_items.iter().enumerate() {
                    let (key, desc) = split_unescaped_colon(raw_d.as_bytes());
                    let m_val = m_items.get(pos).cloned().unwrap_or_else(|| key.clone());
                    let w = String::from_utf8_lossy(key.as_bytes()).chars().count();
                    let eff_desc = if show_desc { desc } else { None };
                    if eff_desc.is_some() {
                        has_desc = true;
                        max_w = max_w.max(w);
                    }
                    matches.push(m_val);
                    parsed_pairs.push((key, eff_desc));
                }

                for (key, desc) in parsed_pairs {
                    if let Some(d) = desc {
                        let key_str = String::from_utf8_lossy(key.as_bytes());
                        let pad = max_w.saturating_sub(key_str.chars().count()) + 2;
                        let mut line = String::with_capacity(key.len() + pad + sep.len() + d.len());
                        line.push_str(&key_str);
                        for _ in 0..pad {
                            line.push(' ');
                        }
                        line.push_str(&String::from_utf8_lossy(sep.as_bytes()));
                        line.push_str(&String::from_utf8_lossy(d.as_bytes()));
                        let truncated: String = line.chars().take(max_line_cols).collect();
                        displays.push(SmallBytes::from(truncated));
                    } else {
                        displays.push(key);
                    }
                }

                if !matches.is_empty() {
                    let mut cargs = expl_args.clone();
                    cargs.extend(extra_opts);
                    if has_desc {
                        cargs.push(SmallBytes::from("-l"));
                    }
                    groups.push(CompDescribeGroup {
                        compadd_args: cargs,
                        matches,
                        displays,
                        has_descriptions: has_desc,
                    });
                }
            }

            state.ensure_completion_mut().session.describe = Some(CompDescribeState {
                groups,
                next_index: 0,
            });
            Ok(ExitStatus::SUCCESS)
        }
        b"-g" => {
            // `compdescribe -g <csl2> <args_arr> <matches_arr> <disp_arr>`
            let (Some(csl2_var), Some(args_var), Some(matches_var), Some(disp_var)) =
                (rest.first(), rest.get(1), rest.get(2), rest.get(3))
            else {
                return Ok(ExitStatus::FAILURE);
            };
            let next_group = state
                .ensure_completion_mut()
                .session
                .describe
                .as_mut()
                .and_then(|desc| {
                    if desc.next_index < desc.groups.len() {
                        let g = desc.groups[desc.next_index].clone();
                        desc.next_index += 1;
                        Some(g)
                    } else {
                        None
                    }
                });
            if let Some(g) = next_group {
                let csl2 = if g.has_descriptions {
                    SmallBytes::from("packed")
                } else {
                    SmallBytes::empty()
                };
                set_comp_scalar(state, csl2_var.as_bytes(), csl2);
                set_comp_array(state, args_var.as_bytes(), g.compadd_args);
                set_comp_array(state, matches_var.as_bytes(), g.matches);
                set_comp_array(state, disp_var.as_bytes(), g.displays);
                Ok(ExitStatus::SUCCESS)
            } else {
                Ok(ExitStatus::FAILURE)
            }
        }
        _ => Ok(ExitStatus::FAILURE),
    }
}

/// Splits `item:description` at the first unescaped `:`, unescaping `\` escapes
/// (`\\` -> `\`, `\:` -> `:`) in both key and description matching Zsh `compdescribe`.
fn split_unescaped_colon(bytes: &[u8]) -> (SmallBytes, Option<SmallBytes>) {
    let mut key = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            key.push(bytes[i + 1]);
            i += 2;
        } else if bytes[i] == b':' {
            let mut desc = Vec::with_capacity(bytes.len() - i - 1);
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    desc.push(bytes[j + 1]);
                    j += 2;
                } else {
                    desc.push(bytes[j]);
                    j += 1;
                }
            }
            return (SmallBytes::from(key), Some(SmallBytes::from(desc)));
        } else {
            key.push(bytes[i]);
            i += 1;
        }
    }
    (SmallBytes::from(key), None)
}

/// `compfiles -p|-P|-i|-r|-R ...` used by `_path_files`.
pub(crate) fn builtin_compfiles<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Some(first) = args.first().map(SmallBytes::as_bytes) else {
        return Ok(ExitStatus::FAILURE);
    };
    let rest = &args[1..];
    if first.starts_with(b"-p") || first.starts_with(b"-P") {
        // `compfiles -p[opts] <out_arr> <accex_arr> <skipped> <matcher> <sdirs> <fake_arr> [pats...]`
        let Some(out_var) = rest.first() else {
            return Ok(ExitStatus::FAILURE);
        };
        let dirs_only = first.starts_with(b"-P");
        let existing = read_comp_array(state, out_var.as_bytes());
        let pats = rest.get(6..).unwrap_or(&[]);
        let pre = read_comp_scalar(state, b"PREFIX");
        let pre_str = String::from_utf8_lossy(pre.as_bytes());

        // Determine directory to list from `existing` (which `_path_files` sets to prefix paths,
        // or `[""]` for current directory).
        let base_dirs = if existing.is_empty() {
            vec![SmallBytes::empty()]
        } else {
            existing
        };

        let mut results: Vec<SmallBytes> = Vec::new();
        let cwd_str = world.getcwd().map_or_else(
            |_| "/".to_owned(),
            |c| String::from_utf8_lossy(c.as_bytes()).into_owned(),
        );

        // Extract directory part and leaf prefix from `$PREFIX` if `_path_files` passed it in `base_dirs` or `PREFIX`.
        let (pre_dir, _pre_leaf) = match pre_str.rfind('/') {
            Some(idx) => (&pre_str[..=idx], &pre_str[idx + 1..]),
            None => ("", pre_str.as_ref()),
        };

        for base in &base_dirs {
            let base_s = String::from_utf8_lossy(base.as_bytes());
            let dir_part = if !base_s.is_empty() {
                base_s.as_ref()
            } else {
                pre_dir
            };
            let fs_dir = if dir_part.is_empty() {
                cwd_str.clone()
            } else if Path::new(dir_part).is_absolute() {
                dir_part.to_owned()
            } else {
                format!("{cwd_str}/{dir_part}")
            };
            let Ok(nfb) = osh_core::NulFreeBytes::new(fs_dir.as_bytes()) else {
                continue;
            };
            let Ok(entries) = world.read_dir(&nfb) else {
                continue;
            };
            for ent in entries {
                let name = ent.name.as_bytes();
                if name == b"." || name == b".." || name.starts_with(b".") {
                    continue;
                }
                let full_fs = format!("{fs_dir}/{}", String::from_utf8_lossy(name));
                let is_dir = osh_core::NulFreeBytes::new(full_fs.as_bytes())
                    .ok()
                    .and_then(|p| world.stat(&p).ok())
                    .is_some_and(|st| st.is_dir);
                if dirs_only && !is_dir {
                    continue;
                }
                if !pats.is_empty() && !matches_any_compfiles_pat(name, is_dir, pats) {
                    continue;
                }
                let mut item = Vec::with_capacity(dir_part.len() + 1 + name.len());
                // The caller takes paths, and expands the patterns that this returns.
                escape_pattern_bytes(dir_part.as_bytes(), &mut item);
                if !dir_part.is_empty() && !dir_part.ends_with('/') {
                    item.push(b'/');
                }
                escape_pattern_bytes(name, &mut item);
                if item.contains(&b'\\') {
                    // Without an operator the caller would not expand it, and keep the escapes.
                    item.extend_from_slice(b"(N)");
                }
                results.push(SmallBytes::from(item));
            }
        }
        results.sort();
        results.dedup();
        set_comp_array(state, out_var.as_bytes(), results);
        return Ok(ExitStatus::SUCCESS);
    }
    if first == b"-i" {
        // `compfiles -i <arr> <ign_arr> <ignpar> <prepath>`
        let (Some(arr_var), Some(ign_var)) = (rest.first(), rest.get(1)) else {
            return Ok(ExitStatus::SUCCESS);
        };
        let items = read_comp_array(state, arr_var.as_bytes());
        let igns = read_comp_array(state, ign_var.as_bytes());
        if !igns.is_empty() {
            let opts = PatternOpts {
                extended_glob: true,
                ..PatternOpts::default()
            };
            let compiled: Vec<Pattern> = igns
                .iter()
                .map(|p| compile_pattern_bytes(p.as_bytes(), opts))
                .collect();
            let filtered: Vec<SmallBytes> = items
                .into_iter()
                .filter(|it| !compiled.iter().any(|p| p.is_match(it.as_bytes())))
                .collect();
            set_comp_array(state, arr_var.as_bytes(), filtered);
        }
        return Ok(ExitStatus::SUCCESS);
    }
    if first == b"-r" || first == b"-R" {
        // `compfiles -r <arr> <prefix>` — keep elements matching prefix.
        let (Some(arr_var), Some(pfx)) = (rest.first(), rest.get(1)) else {
            return Ok(ExitStatus::SUCCESS);
        };
        let items = read_comp_array(state, arr_var.as_bytes());
        let pb = pfx.as_bytes();
        let kept: Vec<SmallBytes> = items
            .into_iter()
            .filter(|it| it.as_bytes().starts_with(pb))
            .collect();
        let any = !kept.is_empty();
        set_comp_array(state, arr_var.as_bytes(), kept);
        return Ok(if any {
            ExitStatus::SUCCESS
        } else {
            ExitStatus::FAILURE
        });
    }
    Ok(ExitStatus::SUCCESS)
}

fn matches_any_compfiles_pat(name: &[u8], is_dir: bool, pats: &[SmallBytes]) -> bool {
    let opts = PatternOpts {
        extended_glob: true,
        ..PatternOpts::default()
    };
    for raw_pat in pats {
        let pb = raw_pat.as_bytes();
        // Handle Zsh glob qualifier suffix like `*(/)` or `*(-/)` or `*(*)`.
        if pb == b"*" || pb == b"*(N)" || pb.is_empty() {
            return true;
        }
        if pb.ends_with(b"(/)") || pb.ends_with(b"(-/)") {
            if is_dir {
                let core = pb.split(|&b| b == b'(').next().unwrap_or(b"*");
                if core == b"*" || compile_pattern_bytes(core, opts).is_match(name) {
                    return true;
                }
            }
            continue;
        }
        let core = match pb.iter().rposition(|&b| b == b'(') {
            Some(idx) if pb.ends_with(b")") => &pb[..idx],
            _ => pb,
        };
        if core == b"*" || compile_pattern_bytes(core, opts).is_match(name) {
            return true;
        }
    }
    false
}
