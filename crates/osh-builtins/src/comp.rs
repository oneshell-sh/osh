//! Zsh programmable completion runtime (`zsh/complete`, `zsh/computil`, `zsh/complist`).
//!
//! Coordinates completion widget invocation (`zle -C` / `complete-word` / `list-choices`),
//! special completion parameters (`$words`, `$CURRENT`, `$PREFIX`, `$SUFFIX`, `$IPREFIX`,
//! `$ISUFFIX`, `$QIPREFIX`, `$QISUFFIX`, `$compstate`), and post-completion insertion/listing.

mod compadd;
mod compargs;
mod compset;
mod computil;
mod lexer;
mod match_spec;
mod render;
mod sort;

use std::sync::Arc;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::comp_state::{CompMatch, CompMenuState, CompOverlayAction, CompletionSession};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

pub(crate) use compadd::builtin_compadd;
pub(crate) use compargs::{builtin_comparguments, builtin_compvalues};
pub(crate) use compset::builtin_compset;
pub(crate) use computil::{
    builtin_compdescribe, builtin_compfiles, builtin_compgroups, builtin_comptags, builtin_comptry,
};

use crate::comp::lexer::analyze_completion_line;
use crate::comp::render::{
    OverlayBuildCtx, apply_menu_match, compute_unambiguous, format_match_insertion,
    kept_overlay_snapshot, present_list, step_menu_next,
};
use crate::comp::sort::finalize_comp_groups;

/// Runs a `zle -C <widget> <builtin> <func>` completion widget (such as `_main_complete`),
/// updating `$LBUFFER`/`$RBUFFER`/`$BUFFER`/`$CURSOR` and emitting any formatted list.
pub fn invoke_completion_widget<W: OsWorld>(
    builtin_kind: &[u8],
    func_name: &[u8],
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let norm_builtin = builtin_kind.strip_prefix(b".").unwrap_or(builtin_kind);
    let is_list_only = matches!(norm_builtin, b"list-choices" | b"delete-char-or-list");
    let bashautolist = state.get_zsh_option("bashautolist").unwrap_or(false);
    let automenu = state.get_zsh_option("automenu").unwrap_or(true);
    let always_last_prompt = state.get_zsh_option("alwayslastprompt").unwrap_or(true);
    state.ensure_completion_mut().clear_auto_suffix();

    let lbuf = read_comp_scalar(state, b"LBUFFER");
    let rbuf = read_comp_scalar(state, b"RBUFFER");
    // Zsh `delete-char-or-list`: when cursor is not at EOL (`!rbuf.is_empty()`), delete the
    // character under the cursor instead of invoking the completion function.
    if norm_builtin == b"delete-char-or-list" && !rbuf.is_empty() {
        let mut r_str = String::from_utf8_lossy(rbuf.as_bytes()).into_owned();
        if let Some(ch) = r_str.chars().next() {
            r_str.drain(..ch.len_utf8());
            write_zle_lr(state, lbuf.as_bytes(), r_str.as_bytes());
        }
        return Ok(ExitStatus::SUCCESS);
    }
    let mut full_buf = Vec::with_capacity(lbuf.len() + rbuf.len());
    full_buf.extend_from_slice(lbuf.as_bytes());
    full_buf.extend_from_slice(rbuf.as_bytes());

    // Fast path: if menu completion is ALREADY cycling (`current_index.is_some()`) on the
    // unchanged line, advance to the next menu match directly. Otherwise inspect whether a
    // prior Tab deferred listing (`bashautolist`) or already showed the list (`automenu`).
    let (entering_menu, was_bash_pending, suppress_bash_relist) = if !is_list_only {
        let outcome = step_menu_next(state, &lbuf, &rbuf, automenu, bashautolist);
        if let Some((new_lbuf, new_rbuf, ctx, prev_groups)) = outcome.step {
            write_zle_lr(state, new_lbuf.as_bytes(), new_rbuf.as_bytes());
            if always_last_prompt {
                present_list(true, &prev_groups, ctx, state, world, host)?;
            }
            return Ok(ExitStatus::SUCCESS);
        }
        (
            outcome.entering_menu,
            outcome.was_bash_pending,
            outcome.suppress_bash_relist,
        )
    } else {
        (false, false, false)
    };

    let analysis = analyze_completion_line(lbuf.as_bytes(), rbuf.as_bytes());

    // Initialize a fresh CompletionSession on `state`.
    let had_old_list = state.completion_ref().is_some_and(|c| c.menu.list_shown);
    {
        let rt = state.ensure_completion_mut();
        rt.session = CompletionSession {
            active: true,
            widget_builtin: SmallBytes::from_slice(norm_builtin),
            word_start: analysis.word_start,
            word_end: analysis.word_end,
            quote_char: analysis.quote_char,
            raw_word: analysis.raw_word.clone(),
            ..CompletionSession::default()
        };
    }

    // Push a local scope frame for special completion parameters (`words`, `CURRENT`, `PREFIX`, etc.).
    let saved_vars =
        seed_completion_params(state, &analysis, norm_builtin, is_list_only, had_old_list);

    // Save `Fd::STDIN` across `_main_complete` because Zsh's `_main_complete` runs
    // `exec </dev/null` expecting ZLE to keep reading from its separate `SHTTY`.
    let saved_stdin = Fd::new(10)
        .ok()
        .and_then(|min| world.dup_high_cloexec(Fd::STDIN, min).ok());

    // Invoke the completion function (e.g., `_main_complete`).
    let eval_res = host.call_function(state, world, func_name, args);

    if let Some(saved) = saved_stdin {
        let _ = world.dup2(saved, Fd::STDIN);
        let _ = world.close_fd(saved);
    }

    // Read back final `$compstate` decisions before cleaning up the session.
    let cs_insert = read_compstate_entry(state, b"insert");
    let cs_list = read_compstate_entry(state, b"list");
    let cs_old_list = read_compstate_entry(state, b"old_list");
    let cs_to_end = read_compstate_entry(state, b"to_end");
    let to_end = !cs_to_end.is_empty();

    let (mut groups, group_order, word_start, word_end, quote_char, cline_unambig, cline_cur_byte) = {
        let sess = &mut state.ensure_completion_mut().session;
        sess.active = false;
        (
            std::mem::take(&mut sess.groups),
            std::mem::take(&mut sess.group_order),
            sess.word_start,
            sess.word_end,
            sess.quote_char,
            sess.cline_unambig.take(),
            sess.cline_cursor_byte,
        )
    };

    finalize_comp_groups(&mut groups, &group_order);

    let all_matches: Vec<CompMatch> = groups
        .iter()
        .flat_map(|g| g.matches.iter().cloned())
        .collect();
    let has_messages = groups.iter().any(|g| !g.messages.is_empty());

    let want_list = is_list_only
        || cs_list.as_bytes().windows(4).any(|w| w == b"list")
        || cs_list.as_bytes().windows(5).any(|w| w == b"force")
        || has_messages;
    let want_menu = !is_list_only
        && cs_insert
            .as_bytes()
            .split(|&b| b == b' ')
            .any(|tok| tok == b"menu" || tok.starts_with(b"menu:"));
    let want_insert = !is_list_only && !cs_insert.is_empty();

    if all_matches.len() == 1 && want_insert && !has_messages {
        // Unique match without a competing `-x` message: insert directly.
        let m = &all_matches[0];
        let added_space =
            !m.explicit_suffix && m.suf.is_empty() && m.isuf.is_empty() && quote_char.is_none();
        let (inserted, cursor_rel) = format_match_insertion(m, quote_char, to_end, true);
        let ws = word_start.min(full_buf.len());
        let we = word_end.min(full_buf.len()).max(ws);
        let mut new_lbuf = Vec::with_capacity(ws + cursor_rel);
        new_lbuf.extend_from_slice(&full_buf[..ws]);
        new_lbuf.extend_from_slice(&inserted[..cursor_rel]);
        let mut new_rbuf =
            Vec::with_capacity((inserted.len() - cursor_rel) + (full_buf.len() - we));
        new_rbuf.extend_from_slice(&inserted[cursor_rel..]);
        new_rbuf.extend_from_slice(&full_buf[we..]);
        write_zle_lr(state, &new_lbuf, &new_rbuf);
        let rt = state.ensure_completion_mut();
        rt.reset_menu();
        if added_space {
            rt.auto_suffix_len = 1;
            rt.auto_suffix_char = Some(b' ');
        } else if m.auto_remove_suffix && !m.suf.is_empty() {
            rt.auto_suffix_len = m.suf.len();
            rt.auto_suffix_char = m.suf.as_bytes().last().copied();
        }
        if cs_list.as_bytes().windows(5).any(|w| w == b"force") {
            let new_full = [new_lbuf.as_slice(), new_rbuf.as_slice()].concat();
            let ctx = OverlayBuildCtx::from_buf(
                &new_full,
                new_lbuf.len(),
                ws,
                ws + inserted.len(),
                quote_char,
                to_end,
                None,
            );
            present_list(always_last_prompt, &groups, ctx, state, world, host)?;
        } else if always_last_prompt {
            state.ensure_completion_mut().overlay_action = CompOverlayAction::Clear;
        }
    } else if !all_matches.is_empty() {
        let ws = word_start.min(full_buf.len());
        let we = word_end.min(full_buf.len()).max(ws);
        let orig_word = &full_buf[ws..we];

        let (unambig, cursor_byte, used_cline) = if let Some(cu) = cline_unambig {
            let cur = cline_cur_byte.min(cu.len());
            (cu, cur, true)
        } else {
            let (u, _) = compute_unambiguous(&groups);
            let cur = u.len();
            (u, cur, false)
        };

        let mut orig_prefix = Vec::new();
        if let Some(q) = quote_char {
            orig_prefix.push(q);
        }
        orig_prefix.extend_from_slice(analysis.iprefix.as_bytes());
        orig_prefix.extend_from_slice(analysis.prefix.as_bytes());

        // Check if unambiguous string changes (never shrinks) the word text on the line without entering menu.
        // Competing `-x` messages (`has_messages`) suppress automatic prefix extension in Zsh.
        // When the completion function rewrote `$IPREFIX` (e.g. `_arguments` expanding `--=` -> `--prop=`),
        // any non-empty unambiguous change replaces `orig_word`.
        let ipre_rewritten = all_matches
            .first()
            .is_some_and(|m| m.ipre != analysis.iprefix);
        let unambig_changes_text = !entering_menu
            && !want_menu
            && want_insert
            && !has_messages
            && !unambig.is_empty()
            && if used_cline {
                unambig.as_bytes() != orig_word && unambig.len() >= orig_word.len()
            } else if ipre_rewritten {
                unambig.as_bytes() != orig_word
            } else {
                unambig.len() > orig_prefix.len() && unambig.as_bytes().starts_with(&orig_prefix)
            };

        if unambig_changes_text {
            let mut new_lbuf = Vec::with_capacity(ws + cursor_byte);
            new_lbuf.extend_from_slice(&full_buf[..ws]);
            new_lbuf.extend_from_slice(&unambig.as_bytes()[..cursor_byte]);
            let mut new_rbuf =
                Vec::with_capacity((unambig.len() - cursor_byte) + (full_buf.len() - we));
            new_rbuf.extend_from_slice(&unambig.as_bytes()[cursor_byte..]);
            new_rbuf.extend_from_slice(&full_buf[we..]);
            write_zle_lr(state, &new_lbuf, &new_rbuf);
            // Reset menu so the next `\t` re-completes from the extended buffer and lists choices!
            state.ensure_completion_mut().reset_menu();
            if always_last_prompt {
                if want_list && !bashautolist && !is_list_only {
                    let new_full = [new_lbuf.as_slice(), new_rbuf.as_slice()].concat();
                    let ctx = OverlayBuildCtx::from_buf(
                        &new_full,
                        new_lbuf.len(),
                        ws,
                        ws + unambig.len(),
                        quote_char,
                        to_end,
                        None,
                    );
                    present_list(true, &groups, ctx, state, world, host)?;
                } else {
                    state.ensure_completion_mut().overlay_action = CompOverlayAction::Clear;
                }
            }
        } else if entering_menu || want_menu {
            // Menu insertion (either immediate `compstate[insert]=menu` or 2nd/3rd Tab after listing):
            // insert match 0; suppress duplicate list when entering from an already-shown list.
            let mut menu = CompMenuState {
                active: true,
                orig_buffer: SmallBytes::from(full_buf.clone()),
                orig_cursor_byte: lbuf.len(),
                word_start,
                word_end,
                quote_char,
                matches: all_matches,
                current_index: Some(0),
                last_groups: groups.clone(),
                list_shown: want_list,
                bash_pending: false,
                last_lbuffer: lbuf.clone(),
                last_rbuffer: rbuf.clone(),
            };
            let mut inserted_len = we.saturating_sub(ws);
            if let Some((new_lbuf, new_rbuf)) = apply_menu_match(&menu, 0, to_end) {
                inserted_len = (new_lbuf.len() + new_rbuf.len())
                    .saturating_sub(full_buf.len().saturating_sub(we.saturating_sub(ws)));
                menu.last_lbuffer = new_lbuf.clone();
                menu.last_rbuffer = new_rbuf.clone();
                write_zle_lr(state, new_lbuf.as_bytes(), new_rbuf.as_bytes());
            }
            state.ensure_completion_mut().menu = menu;
            if always_last_prompt {
                let ctx = OverlayBuildCtx::from_buf(
                    &full_buf,
                    lbuf.len(),
                    ws,
                    ws + inserted_len,
                    quote_char,
                    to_end,
                    Some(0),
                );
                present_list(true, &groups, ctx, state, world, host)?;
            } else if want_list && !entering_menu {
                crate::comp::render::emit_completion_list(&groups, state, world, host)?;
            }
        } else {
            // Word text did not grow: if cline moved the cursor inside the unchanged word
            // (e.g. `a.bC|.cB.dA` -> `a|.bC.cB.dA`), reposition cursor AND emit the list!
            let (cur_lbuf, cur_rbuf) = if used_cline
                && !unambig.is_empty()
                && unambig.as_bytes() == orig_word
                && ws + cursor_byte != lbuf.len()
            {
                let mut nl = Vec::with_capacity(ws + cursor_byte);
                nl.extend_from_slice(&full_buf[..ws]);
                nl.extend_from_slice(&unambig.as_bytes()[..cursor_byte]);
                let mut nr =
                    Vec::with_capacity((unambig.len() - cursor_byte) + (full_buf.len() - we));
                nr.extend_from_slice(&unambig.as_bytes()[cursor_byte..]);
                nr.extend_from_slice(&full_buf[we..]);
                write_zle_lr(state, &nl, &nr);
                (SmallBytes::from(nl), SmallBytes::from(nr))
            } else {
                (lbuf, rbuf)
            };
            let defer_for_bash =
                !is_list_only && bashautolist && (!was_bash_pending || suppress_bash_relist);
            let show_now = want_list && !defer_for_bash;
            let cur_cursor_byte = cur_lbuf.len();
            let menu = CompMenuState {
                active: !is_list_only,
                orig_buffer: SmallBytes::from(full_buf.clone()),
                orig_cursor_byte: cur_cursor_byte,
                word_start,
                word_end,
                quote_char,
                matches: all_matches,
                current_index: None,
                last_groups: groups.clone(),
                list_shown: show_now,
                bash_pending: defer_for_bash,
                last_lbuffer: cur_lbuf,
                last_rbuffer: cur_rbuf,
            };
            state.ensure_completion_mut().menu = menu;
            if show_now {
                let ctx = OverlayBuildCtx::from_buf(
                    &full_buf,
                    cur_cursor_byte,
                    ws,
                    we,
                    quote_char,
                    to_end,
                    None,
                );
                present_list(always_last_prompt, &groups, ctx, state, world, host)?;
            } else if always_last_prompt {
                state.ensure_completion_mut().overlay_action = CompOverlayAction::Clear;
            }
        }
    } else if cs_old_list.as_bytes() == b"keep" {
        // `_oldlist` requested keeping the previous list/menu across Tab presses.
        let kept_step = if entering_menu || want_menu {
            let rt = state.ensure_completion_mut();
            if rt.menu.active && !rt.menu.matches.is_empty() {
                rt.menu.current_index = Some(0);
                rt.menu.bash_pending = false;
                if let Some((nl, nr)) = apply_menu_match(&rt.menu, 0, to_end) {
                    rt.menu.last_lbuffer = nl.clone();
                    rt.menu.last_rbuffer = nr.clone();
                    Some((nl, nr))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let keep_sel = (entering_menu || want_menu).then_some(0);
        if let Some((nl, nr)) = kept_step {
            write_zle_lr(state, nl.as_bytes(), nr.as_bytes());
            if always_last_prompt {
                let (prev_groups, ctx) = kept_overlay_snapshot(
                    state,
                    &full_buf,
                    lbuf.len(),
                    word_start,
                    word_end,
                    quote_char,
                    to_end,
                    keep_sel,
                );
                if !prev_groups.is_empty() {
                    present_list(true, &prev_groups, ctx, state, world, host)?;
                }
            }
        } else if want_list && !suppress_bash_relist {
            let (prev_groups, ctx) = kept_overlay_snapshot(
                state,
                &full_buf,
                lbuf.len(),
                word_start,
                word_end,
                quote_char,
                to_end,
                keep_sel,
            );
            if !prev_groups.is_empty() {
                present_list(always_last_prompt, &prev_groups, ctx, state, world, host)?;
            }
        }
    } else if has_messages {
        let ctx = OverlayBuildCtx::from_buf(
            &full_buf,
            lbuf.len(),
            word_start,
            word_end,
            quote_char,
            to_end,
            None,
        );
        present_list(always_last_prompt, &groups, ctx, state, world, host)?;
        state.ensure_completion_mut().menu = CompMenuState::default();
        if !always_last_prompt {
            state.ensure_completion_mut().reset_menu();
        }
    } else {
        state.ensure_completion_mut().reset_menu();
        if always_last_prompt {
            state.ensure_completion_mut().overlay_action = CompOverlayAction::Clear;
        }
    }

    restore_completion_params(state, saved_vars);
    eval_res
}

fn seed_completion_params(
    state: &mut ShellState,
    analysis: &lexer::CompLineAnalysis,
    norm_builtin: &[u8],
    is_list_only: bool,
    had_old_list: bool,
) -> Vec<(osh_core::Symbol, Option<Value>)> {
    let mut saved = Vec::new();
    let mut save_and_set = |state: &mut ShellState, name: &[u8], val: Value| {
        let sym = state.intern(name);
        let prev = state.core.scopes.get(sym).and_then(|s| s.value.clone());
        saved.push((sym, prev));
        let policy = state.core.options;
        let _ = state
            .core
            .scopes
            .set_var(sym, val, AssignScope::Default, &policy);
    };

    let quote_str = match analysis.quote_char {
        Some(b'"') => SmallBytes::from("\""),
        Some(b'\'') => SmallBytes::from("'"),
        _ => SmallBytes::empty(),
    };
    let quoting_str = match analysis.quote_char {
        Some(b'"') => SmallBytes::from("double"),
        Some(b'\'') => SmallBytes::from("single"),
        _ => SmallBytes::empty(),
    };

    let mut compstate: FxHashMap<SmallBytes, SmallBytes> = FxHashMap::default();
    compstate.insert(
        SmallBytes::from("context"),
        SmallBytes::from(analysis.context),
    );
    compstate.insert(SmallBytes::from("parameter"), analysis.parameter.clone());
    compstate.insert(SmallBytes::from("redirect"), analysis.redirect.clone());
    compstate.insert(SmallBytes::from("vared"), SmallBytes::empty());
    compstate.insert(SmallBytes::from("quote"), quote_str.clone());
    compstate.insert(SmallBytes::from("all_quotes"), quote_str);
    compstate.insert(SmallBytes::from("quoting"), quoting_str);
    compstate.insert(SmallBytes::from("nmatches"), SmallBytes::from("0"));
    compstate.insert(
        SmallBytes::from("alternate_nmatches"),
        SmallBytes::from("0"),
    );
    compstate.insert(SmallBytes::from("total_matchers"), SmallBytes::from("1"));
    compstate.insert(SmallBytes::from("matcher"), SmallBytes::from("1"));
    compstate.insert(SmallBytes::from("matcher_string"), SmallBytes::empty());
    compstate.insert(SmallBytes::from("restore"), SmallBytes::from("auto"));
    compstate.insert(
        SmallBytes::from("list"),
        if is_list_only {
            SmallBytes::from("list")
        } else {
            SmallBytes::from("autolist ambiguous")
        },
    );
    compstate.insert(SmallBytes::from("list_max"), SmallBytes::from("100"));
    compstate.insert(SmallBytes::from("list_lines"), SmallBytes::from("0"));
    compstate.insert(
        SmallBytes::from("insert"),
        if is_list_only {
            SmallBytes::empty()
        } else if norm_builtin == b"menu-complete" {
            SmallBytes::from("menu")
        } else {
            SmallBytes::from("automenu-unambiguous")
        },
    );
    compstate.insert(SmallBytes::from("to_end"), SmallBytes::from("match"));
    compstate.insert(SmallBytes::from("exact"), SmallBytes::empty());
    compstate.insert(SmallBytes::from("exact_string"), SmallBytes::empty());
    compstate.insert(SmallBytes::from("pattern_match"), SmallBytes::from("*"));
    compstate.insert(SmallBytes::from("pattern_insert"), SmallBytes::from("menu"));
    compstate.insert(SmallBytes::from("unambiguous"), SmallBytes::empty());
    compstate.insert(
        SmallBytes::from("unambiguous_cursor"),
        SmallBytes::from("1"),
    );
    compstate.insert(
        SmallBytes::from("unambiguous_positions"),
        SmallBytes::empty(),
    );
    compstate.insert(SmallBytes::from("insert_positions"), SmallBytes::empty());
    compstate.insert(
        SmallBytes::from("old_list"),
        if had_old_list {
            SmallBytes::from("shown")
        } else {
            SmallBytes::empty()
        },
    );
    compstate.insert(SmallBytes::from("old_insert"), SmallBytes::empty());
    compstate.insert(SmallBytes::from("last_prompt"), SmallBytes::from("yes"));
    compstate.insert(SmallBytes::from("ignored"), SmallBytes::from("0"));

    save_and_set(state, b"words", Value::DenseArray(analysis.words.clone()));
    save_and_set(state, b"CURRENT", Value::Integer(analysis.current as i64));
    save_and_set(state, b"PREFIX", Value::Scalar(analysis.prefix.clone()));
    save_and_set(state, b"SUFFIX", Value::Scalar(analysis.suffix.clone()));
    save_and_set(state, b"IPREFIX", Value::Scalar(analysis.iprefix.clone()));
    save_and_set(state, b"ISUFFIX", Value::Scalar(analysis.isuffix.clone()));
    save_and_set(state, b"QIPREFIX", Value::Scalar(analysis.qiprefix.clone()));
    save_and_set(state, b"QISUFFIX", Value::Scalar(analysis.qisuffix.clone()));
    save_and_set(state, b"compstate", Value::AssocArray(Arc::new(compstate)));
    save_and_set(state, b"BUFFERLINES", Value::Integer(1));
    saved
}

fn restore_completion_params(
    state: &mut ShellState,
    saved: Vec<(osh_core::Symbol, Option<Value>)>,
) {
    let policy = state.core.options;
    for (sym, prev) in saved {
        match prev {
            Some(val) => {
                let _ = state
                    .core
                    .scopes
                    .set_var(sym, val, AssignScope::Default, &policy);
            }
            None => {
                let _ = state.core.scopes.unset_var(sym);
            }
        }
    }
}

/// Syncs dynamic `$compstate[nmatches]`, `$compstate[list_lines]`, `$compstate[unambiguous]`,
/// `$compstate[unambiguous_cursor]`, and `$compstate[insert_positions]` after any `compadd` call.
pub(crate) fn sync_compstate_metrics(state: &mut ShellState) {
    let (nmatches, list_lines, unambig, unambig_cur, insert_pos) = {
        let rt = state.ensure_completion_mut();
        let n = rt.session.total_matches();
        let ll = rt.session.estimated_list_lines();
        if let Some(ref cu) = rt.session.cline_unambig {
            let cur_chars = String::from_utf8_lossy(
                &cu.as_bytes()[..rt.session.cline_cursor_byte.min(cu.len())],
            )
            .chars()
            .count();
            (
                n,
                ll,
                cu.clone(),
                cur_chars + 1,
                rt.session.cline_insert_positions.clone(),
            )
        } else {
            let (u, uc) = compute_unambiguous(&rt.session.groups);
            let ip = if n > 0 {
                let u_chars = String::from_utf8_lossy(u.as_bytes()).chars().count();
                SmallBytes::from((rt.session.word_start + u_chars).to_string())
            } else {
                SmallBytes::empty()
            };
            (n, ll, u, uc, ip)
        }
    };
    set_compstate_entry(state, b"nmatches", SmallBytes::from(nmatches.to_string()));
    set_compstate_entry(
        state,
        b"list_lines",
        SmallBytes::from(list_lines.to_string()),
    );
    set_compstate_entry(state, b"unambiguous", unambig);
    set_compstate_entry(
        state,
        b"unambiguous_cursor",
        SmallBytes::from(unambig_cur.to_string()),
    );
    set_compstate_entry(state, b"insert_positions", insert_pos);
}

pub(crate) fn set_compstate_entry(state: &mut ShellState, key: &[u8], value: SmallBytes) {
    let sym = state.intern(b"compstate");
    let mut map = match state.core.scopes.get(sym).and_then(|s| s.value.clone()) {
        Some(Value::AssocArray(m)) => m,
        _ => Arc::default(),
    };
    Arc::make_mut(&mut map).insert(SmallBytes::from_slice(key), value);
    let policy = state.core.options;
    let _ = state
        .core
        .scopes
        .set_var(sym, Value::AssocArray(map), AssignScope::Default, &policy);
}

pub(crate) fn read_compstate_entry(state: &ShellState, key: &[u8]) -> SmallBytes {
    let Some(sym) = state.core.interner.lookup(b"compstate") else {
        return SmallBytes::empty();
    };
    let Some(Value::AssocArray(map)) = state.core.scopes.get(sym).and_then(|s| s.value.as_ref())
    else {
        return SmallBytes::empty();
    };
    map.get(&SmallBytes::from_slice(key))
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn read_comp_scalar(state: &ShellState, name: &[u8]) -> SmallBytes {
    state
        .core
        .interner
        .lookup(name)
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '))
        .unwrap_or_default()
}

pub(crate) fn read_comp_int(state: &ShellState, name: &[u8]) -> i64 {
    state
        .core
        .interner
        .lookup(name)
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map_or(0, Value::to_int)
}

pub(crate) fn read_comp_array(state: &ShellState, name: &[u8]) -> Vec<SmallBytes> {
    let Some(sym) = state.core.interner.lookup(name) else {
        return Vec::new();
    };
    let Some(val) = state.core.scopes.get(sym).and_then(|s| s.value.as_ref()) else {
        return Vec::new();
    };
    val.as_slice_elements()
}

pub(crate) fn set_comp_scalar(state: &mut ShellState, name: &[u8], val: SmallBytes) {
    let sym = state.intern(name);
    let policy = state.core.options;
    let _ = state
        .core
        .scopes
        .set_var(sym, Value::Scalar(val), AssignScope::Default, &policy);
}

pub(crate) fn set_comp_int(state: &mut ShellState, name: &[u8], val: i64) {
    let sym = state.intern(name);
    let policy = state.core.options;
    let _ = state
        .core
        .scopes
        .set_var(sym, Value::Integer(val), AssignScope::Default, &policy);
}

pub(crate) fn set_comp_array(state: &mut ShellState, name: &[u8], elems: Vec<SmallBytes>) {
    let sym = state.intern(name);
    let policy = state.core.options;
    let _ = state
        .core
        .scopes
        .set_var(sym, Value::DenseArray(elems), AssignScope::Default, &policy);
}

fn write_zle_lr(state: &mut ShellState, lbuf: &[u8], rbuf: &[u8]) {
    state.publish_zle_line(
        &String::from_utf8_lossy(lbuf),
        &String::from_utf8_lossy(rbuf),
    );
}
