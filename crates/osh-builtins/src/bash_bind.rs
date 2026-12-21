//! Bash `bind` builtin backed by lazily initialized GNU Readline state on [`osh_state::ZleState`].

use std::collections::BTreeMap;

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_state::ShellState;
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{write_all_fd, write_builtin_stderr};

/// Standard GNU Readline 8.x / Bash 5.x function names listed by `bind -l`.
const READLINE_FUNCTIONS_RAW: &str = "\
abort accept-line alias-expand-line arrow-key-prefix backward-byte backward-char \
backward-delete-char backward-kill-line backward-kill-word backward-word bash-vi-complete \
beginning-of-history beginning-of-line bracketed-paste-begin call-last-kbd-macro capitalize-word \
character-search character-search-backward clear-display clear-screen complete complete-command \
complete-filename complete-hostname complete-into-braces complete-username complete-variable \
copy-backward-word copy-forward-word copy-region-as-kill dabbrev-expand delete-char \
delete-char-or-list delete-horizontal-space digit-argument display-shell-version \
do-lowercase-version downcase-word dump-functions dump-macros dump-variables \
dynamic-complete-history edit-and-execute-command emacs-editing-mode end-kbd-macro \
end-of-history end-of-line exchange-point-and-mark execute-named-command export-completions \
fetch-history forward-backward-delete-char forward-byte forward-char forward-search-history \
forward-word glob-complete-word glob-expand-word glob-list-expansions \
history-and-alias-expand-line history-expand-line history-search-backward history-search-forward \
history-substring-search-backward history-substring-search-forward insert-comment \
insert-completions insert-last-argument kill-line kill-region kill-whole-line kill-word \
magic-space menu-complete menu-complete-backward next-history next-screen-line \
non-incremental-forward-search-history non-incremental-forward-search-history-again \
non-incremental-reverse-search-history non-incremental-reverse-search-history-again \
old-menu-complete operate-and-get-next overwrite-mode possible-command-completions \
possible-completions possible-filename-completions possible-hostname-completions \
possible-username-completions possible-variable-completions previous-history previous-screen-line \
print-last-kbd-macro quoted-insert redraw-current-line re-read-init-file reverse-search-history \
revert-line self-insert set-mark shell-backward-kill-word shell-backward-word shell-expand-line \
shell-forward-word shell-kill-word shell-transpose-words skip-csi-sequence spell-correct-word \
start-kbd-macro tab-insert tilde-expand transpose-chars transpose-words tty-status undo \
universal-argument unix-filename-rubout unix-line-discard unix-word-rubout upcase-word \
vi-append-eol vi-append-mode vi-arg-digit vi-back-to-indent vi-backward-bigword vi-backward-word \
vi-bword vi-bWord vi-change-case vi-change-char vi-change-to vi-char-search vi-column vi-complete \
vi-delete vi-delete-to vi-edit-and-execute-command vi-editing-mode vi-end-bigword vi-end-word \
vi-eword vi-eWord vi-fetch-history vi-first-print vi-forward-bigword vi-forward-word vi-fword \
vi-fWord vi-goto-mark vi-insert-beg vi-insertion-mode vi-match vi-movement-mode vi-next-word \
vi-overstrike vi-overstrike-delete vi-prev-word vi-put vi-redo vi-replace vi-rubout vi-search \
vi-search-again vi-set-mark vi-subst vi-tilde-expand vi-undo vi-unix-word-rubout vi-yank-arg \
vi-yank-pop vi-yank-to yank yank-last-arg yank-nth-arg yank-pop";

/// Default GNU Readline variables (`key=val` pairs) listed by `bind -v` / `bind -V`.
const DEFAULT_RL_VARS_RAW: &str = "\
bell-style=audible bind-tty-special-chars=on blink-matching-paren=off byte-oriented=off \
colored-completion-prefix=off colored-stats=off comment-begin=# completion-display-width=-1 \
completion-ignore-case=off completion-map-case=off completion-prefix-display-length=0 \
completion-query-items=100 convert-meta=off disable-completion=off echo-control-characters=on \
editing-mode=emacs emacs-mode-string=@ enable-active-region=off enable-bracketed-paste=off \
enable-keypad=off enable-meta-key=on expand-tilde=off force-meta-prefix=off \
history-preserve-point=off history-size=-1 horizontal-scroll-mode=off input-meta=on \
keymap=emacs keyseq-timeout=500 mark-directories=on mark-modified-lines=off \
mark-symlinked-directories=off match-hidden-files=on menu-complete-display-prefix=off \
meta-flag=on output-meta=on page-completions=on prefer-visible-bell=on \
print-completions-horizontally=off revert-all-at-newline=off search-ignore-case=off \
show-all-if-ambiguous=off show-all-if-unmodified=off show-mode-in-prompt=off \
skip-completed-text=off vi-cmd-mode-string=(cmd) vi-ins-mode-string=(ins) visible-stats=off";

const DEFAULT_EMACS_BINDINGS_RAW: &str = "\
\\C-a=beginning-of-line \\C-b=backward-char \\C-d=delete-char \\C-e=end-of-line \
\\C-f=forward-char \\C-g=abort \\C-h=backward-delete-char \\C-i=complete \\C-j=accept-line \
\\C-k=kill-line \\C-l=clear-screen \\C-m=accept-line \\C-n=next-history \\C-p=previous-history \
\\C-q=quoted-insert \\C-r=reverse-search-history \\C-s=forward-search-history \
\\C-t=transpose-chars \\C-u=unix-line-discard \\C-v=quoted-insert \\C-w=unix-word-rubout \
\\C-x\\C-e=edit-and-execute-command \\C-x\\C-g=abort \\C-x\\C-r=re-read-init-file \
\\C-x\\C-u=undo \\C-x\\C-x=exchange-point-and-mark \\C-x\\C-?=backward-kill-line \
\\C-y=yank \\C-_=undo \\C-?=backward-delete-char \\e<=beginning-of-history \\e>=end-of-history \
\\eb=backward-word \\ec=capitalize-word \\ed=kill-word \\ef=forward-word \\el=downcase-word \
\\eu=upcase-word \\ey=yank-pop \\e\\C-g=abort \\e\\C-h=backward-kill-word \
\\e\\C-i=dynamic-complete-history \\e\\C-r=revert-line \\e\\C-y=yank-nth-arg \
\\e\\C-?=backward-kill-word \\e[1;3C=forward-word \\e[1;3D=backward-word \
\\e[1;5C=forward-word \\e[1;5D=backward-word \\e[1~=beginning-of-line \
\\e[200~=bracketed-paste-begin \\e[3~=delete-char \\e[4~=end-of-line \
\\e[5~=beginning-of-history \\e[6~=end-of-history \\e[7~=beginning-of-line \\e[8~=end-of-line \
\\e[A=previous-history \\e[B=next-history \\e[C=forward-char \\e[D=backward-char \
\\e[F=end-of-line \\e[H=beginning-of-line \\eOA=previous-history \\eOB=next-history \
\\eOC=forward-char \\eOD=backward-char \\eOF=end-of-line \\eOH=beginning-of-line";

const DEFAULT_VI_INSERT_BINDINGS_RAW: &str = "\
\\C-d=vi-eof-maybe \\C-h=backward-delete-char \\C-i=complete \\C-j=accept-line \\C-m=accept-line \
\\C-n=next-history \\C-p=previous-history \\C-r=reverse-search-history \\C-u=unix-line-discard \
\\C-v=quoted-insert \\C-w=vi-unix-word-rubout \\C-?=backward-delete-char \\e=vi-movement-mode";

const DEFAULT_VI_CMD_BINDINGS_RAW: &str = "\
\\C-j=accept-line \\C-m=accept-line h=backward-char j=next-history k=previous-history \
l=forward-char i=vi-insertion-mode a=vi-append-mode A=vi-append-eol I=vi-insert-beg \
w=vi-next-word b=vi-prev-word e=vi-end-word x=vi-delete u=vi-undo p=vi-put \
0=beginning-of-line $=end-of-line";

fn readline_functions() -> impl Iterator<Item = &'static str> {
    READLINE_FUNCTIONS_RAW.split_ascii_whitespace()
}

fn parse_kv_pairs(raw: &'static str) -> impl Iterator<Item = (&'static str, &'static str)> {
    raw.split_ascii_whitespace()
        .filter_map(|tok| tok.split_once('='))
}

fn canonical_keymap(name: &[u8]) -> Option<&'static str> {
    match name {
        b"emacs" | b"emacs-standard" | b"emacs-meta" | b"emacs-ctlx" => Some("emacs"),
        b"vi" | b"vi-move" | b"vi-command" => Some("vi-command"),
        b"vi-insert" => Some("vi-insert"),
        _ => None,
    }
}

fn ensure_rl_init(state: &mut ShellState) {
    let rl = state.ensure_zle_mut().ensure_bash_rl_mut();
    if rl.initialized {
        return;
    }
    rl.initialized = true;
    rl.active_keymap = SmallBytes::from("emacs");
    for (k, v) in parse_kv_pairs(DEFAULT_RL_VARS_RAW) {
        rl.vars.insert(SmallBytes::from(k), SmallBytes::from(v));
    }
    for (km, table) in [
        ("emacs", DEFAULT_EMACS_BINDINGS_RAW),
        ("vi-insert", DEFAULT_VI_INSERT_BINDINGS_RAW),
        ("vi-command", DEFAULT_VI_CMD_BINDINGS_RAW),
    ] {
        let map = rl.bindings.entry(SmallBytes::from(km)).or_default();
        for (seq, func) in parse_kv_pairs(table) {
            map.insert(SmallBytes::from(seq), SmallBytes::from(func));
        }
    }
}

fn is_known_function(name: &[u8]) -> bool {
    readline_functions().any(|f| f.as_bytes() == name)
}

#[derive(Default)]
struct BindOpts {
    list_funcs: bool,
    print_p: bool,
    print_upper_p: bool,
    print_s: bool,
    print_upper_s: bool,
    print_v: bool,
    print_upper_v: bool,
    print_upper_x: bool,
    keymap: Option<SmallBytes>,
    init_file: Option<SmallBytes>,
    query_func: Option<SmallBytes>,
    unbind_func: Option<SmallBytes>,
    remove_seq: Option<SmallBytes>,
    x_specs: Vec<SmallBytes>,
}

/// Bash `bind [-lpsvPSVX] [-m keymap] [-f filename] [-q name] [-u name] [-r keyseq] [-x keyseq:shell-command] [keyseq:readline-function | readline-command]`
pub(crate) fn builtin_bind<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut opts = BindOpts::default();
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'l' => opts.list_funcs = true,
            b'p' => opts.print_p = true,
            b'P' => opts.print_upper_p = true,
            b's' => opts.print_s = true,
            b'S' => opts.print_upper_s = true,
            b'v' => opts.print_v = true,
            b'V' => opts.print_upper_v = true,
            b'X' => opts.print_upper_x = true,
            b'm' => match fp.take_arg_or_err(state, world, "bind", b'm') {
                Ok(v) => opts.keymap = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b'f' => match fp.take_arg_or_err(state, world, "bind", b'f') {
                Ok(v) => opts.init_file = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b'q' => match fp.take_arg_or_err(state, world, "bind", b'q') {
                Ok(v) => opts.query_func = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b'u' => match fp.take_arg_or_err(state, world, "bind", b'u') {
                Ok(v) => opts.unbind_func = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b'r' => match fp.take_arg_or_err(state, world, "bind", b'r') {
                Ok(v) => opts.remove_seq = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b'x' => match fp.take_arg_or_err(state, world, "bind", b'x') {
                Ok(v) => opts.x_specs.push(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "bind", c)),
        }
    }

    ensure_rl_init(state);

    let keymap = if let Some(ref km) = opts.keymap {
        let Some(canon) = canonical_keymap(km.as_bytes()) else {
            write_builtin_stderr(
                state,
                world,
                "bind",
                &format!(
                    "`{}': invalid keymap name",
                    String::from_utf8_lossy(km.as_bytes())
                ),
            );
            return Ok(ExitStatus::FAILURE);
        };
        SmallBytes::from(canon)
    } else {
        state
            .ensure_zle_mut()
            .ensure_bash_rl_mut()
            .active_keymap
            .clone()
    };

    let mut status = ExitStatus::SUCCESS;

    if let Some(ref path) = opts.init_file
        && !read_init_file(state, world, &keymap, path.as_bytes())
    {
        status = ExitStatus::FAILURE;
    }

    for spec in &opts.x_specs {
        apply_x_binding(state, &keymap, spec.as_bytes());
    }

    if let Some(ref seq) = opts.remove_seq {
        let key = unquote_keyseq(seq.as_bytes());
        let rl = state.ensure_zle_mut().ensure_bash_rl_mut();
        if let Some(m) = rl.bindings.get_mut(&keymap) {
            m.remove(&key);
        }
        if let Some(m) = rl.macros.get_mut(&keymap) {
            m.remove(&key);
        }
        if let Some(m) = rl.x_bindings.get_mut(&keymap) {
            m.remove(&key);
        }
    }

    if let Some(ref func) = opts.unbind_func {
        if !is_known_function(func.as_bytes()) {
            write_builtin_stderr(
                state,
                world,
                "bind",
                &format!(
                    "`{}': unknown function name",
                    String::from_utf8_lossy(func.as_bytes())
                ),
            );
            status = ExitStatus::FAILURE;
        } else {
            let rl = state.ensure_zle_mut().ensure_bash_rl_mut();
            if let Some(m) = rl.bindings.get_mut(&keymap) {
                m.retain(|_, v| v != func);
            }
        }
    }

    let mut active_km = keymap;
    for arg in fp.rest() {
        apply_bind_line(state, world, &mut active_km, arg.as_bytes());
    }

    if opts.list_funcs {
        let mut out = Vec::new();
        for f in readline_functions() {
            out.extend_from_slice(f.as_bytes());
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    if opts.print_p || opts.print_upper_p {
        print_bindings(state, world, &active_km, opts.print_upper_p)?;
    }
    if opts.print_s || opts.print_upper_s {
        print_macros(state, world, &active_km, opts.print_upper_s)?;
    }
    if opts.print_v || opts.print_upper_v {
        print_vars(state, world, opts.print_upper_v)?;
    }
    if opts.print_upper_x {
        print_x_bindings(state, world, &active_km)?;
    }
    if let Some(ref func) = opts.query_func
        && !query_function(state, world, &active_km, func.as_bytes())?
    {
        status = ExitStatus::FAILURE;
    }

    Ok(status)
}

fn read_init_file<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    keymap: &SmallBytes,
    path: &[u8],
) -> bool {
    let Ok(nfb) = NulFreeBytes::new(path) else {
        write_builtin_stderr(state, world, "bind", "invalid filename");
        return false;
    };
    let Ok(fd) = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0) else {
        write_builtin_stderr(
            state,
            world,
            "bind",
            &format!(
                "{}: cannot read: No such file or directory",
                String::from_utf8_lossy(path)
            ),
        );
        return false;
    };
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => {
                let _ = world.close_fd(fd);
                return false;
            }
        }
    }
    let _ = world.close_fd(fd);
    let mut cur_km = keymap.clone();
    for line in data.split(|&b| b == b'\n') {
        let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
        apply_bind_line(state, world, &mut cur_km, trimmed);
    }
    true
}

fn apply_x_binding(state: &mut ShellState, keymap: &SmallBytes, spec: &[u8]) {
    let Some((raw_key, raw_cmd)) = split_binding_pair(spec) else {
        return;
    };
    let key = unquote_keyseq(raw_key);
    let cmd = unquote_value(raw_cmd);
    let rl = state.ensure_zle_mut().ensure_bash_rl_mut();
    if let Some(m) = rl.bindings.get_mut(keymap) {
        m.remove(&key);
    }
    if let Some(m) = rl.macros.get_mut(keymap) {
        m.remove(&key);
    }
    rl.x_bindings
        .entry(keymap.clone())
        .or_default()
        .insert(key, cmd);
}

fn apply_bind_line<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    keymap: &mut SmallBytes,
    raw: &[u8],
) {
    let trimmed = raw.trim_ascii();
    if trimmed.is_empty() || trimmed.starts_with(b"#") {
        return;
    }
    if let Some(rest) = trimmed.strip_prefix(b"set")
        && rest.first().is_some_and(u8::is_ascii_whitespace)
    {
        let mut parts = rest.trim_ascii().splitn(2, u8::is_ascii_whitespace);
        let var = parts.next().unwrap_or(b"");
        let val = parts.next().map_or(b"on".as_slice(), |v| v.trim_ascii());
        let rl = state.ensure_zle_mut().ensure_bash_rl_mut();
        if !rl.vars.contains_key(var) {
            let msg = format!(
                "readline: {}: unknown variable name\n",
                String::from_utf8_lossy(var)
            );
            let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
            return;
        }
        let val_sb = SmallBytes::from_slice(val);
        rl.vars.insert(SmallBytes::from_slice(var), val_sb.clone());
        if var == b"keymap"
            && let Some(canon) = canonical_keymap(val)
        {
            rl.active_keymap = SmallBytes::from(canon);
            *keymap = rl.active_keymap.clone();
        } else if var == b"editing-mode" {
            let target = match val {
                b"vi" => Some("vi-insert"),
                b"emacs" => Some("emacs"),
                _ => None,
            };
            if let Some(t) = target {
                rl.active_keymap = SmallBytes::from(t);
                rl.vars
                    .insert(SmallBytes::from("keymap"), SmallBytes::from(t));
                *keymap = rl.active_keymap.clone();
            }
        }
        return;
    }
    let Some((raw_key, raw_val)) = split_binding_pair(trimmed) else {
        return;
    };
    let key = unquote_keyseq(raw_key);
    let val_trim = raw_val.trim_ascii();
    let rl = state.ensure_zle_mut().ensure_bash_rl_mut();
    if let Some(m) = rl.x_bindings.get_mut(keymap) {
        m.remove(&key);
    }
    if val_trim.starts_with(b"\"") {
        let mac = unquote_value(val_trim);
        if let Some(m) = rl.bindings.get_mut(keymap) {
            m.remove(&key);
        }
        rl.macros
            .entry(keymap.clone())
            .or_default()
            .insert(key, mac);
    } else {
        if let Some(m) = rl.macros.get_mut(keymap) {
            m.remove(&key);
        }
        rl.bindings
            .entry(keymap.clone())
            .or_default()
            .insert(key, SmallBytes::from_slice(val_trim));
    }
}

fn split_binding_pair(spec: &[u8]) -> Option<(&[u8], &[u8])> {
    let s = spec.trim_ascii();
    let mut in_quote = false;
    let mut esc = false;
    for (i, &b) in s.iter().enumerate() {
        if esc {
            esc = false;
            continue;
        }
        match b {
            b'\\' if in_quote => esc = true,
            b'"' => in_quote = !in_quote,
            b':' if !in_quote => return Some((s[..i].trim_ascii(), s[i + 1..].trim_ascii())),
            _ => {}
        }
    }
    None
}

fn unquote_keyseq(raw: &[u8]) -> SmallBytes {
    let t = raw.trim_ascii();
    if t.len() >= 2 && t[0] == b'"' && t[t.len() - 1] == b'"' {
        SmallBytes::from_slice(&t[1..t.len() - 1])
    } else {
        SmallBytes::from_slice(t)
    }
}

fn unquote_value(raw: &[u8]) -> SmallBytes {
    let t = raw.trim_ascii();
    if t.len() >= 2 && t[0] == b'"' && t[t.len() - 1] == b'"' {
        let inner = &t[1..t.len() - 1];
        let mut out = Vec::with_capacity(inner.len());
        let mut i = 0;
        while i < inner.len() {
            if inner[i] == b'\\' && i + 1 < inner.len() && matches!(inner[i + 1], b'"' | b'\\') {
                out.push(inner[i + 1]);
                i += 2;
            } else {
                out.push(inner[i]);
                i += 1;
            }
        }
        SmallBytes::from(out)
    } else {
        SmallBytes::from_slice(t)
    }
}

fn keys_by_func<'a>(
    map: Option<&'a BTreeMap<SmallBytes, SmallBytes>>,
) -> BTreeMap<&'a [u8], Vec<&'a [u8]>> {
    let mut grouped: BTreeMap<&'a [u8], Vec<&'a [u8]>> = BTreeMap::new();
    if let Some(m) = map {
        for (k, f) in m {
            grouped.entry(f.as_bytes()).or_default().push(k.as_bytes());
        }
    }
    grouped
}

fn print_bindings<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    keymap: &SmallBytes,
    readable: bool,
) -> Result<(), VmError> {
    let map = state
        .zle_ref()
        .and_then(|z| z.bash_rl.as_deref())
        .and_then(|rl| rl.bindings.get(keymap));
    let grouped = keys_by_func(map);
    let mut out = Vec::new();
    for func in readline_functions() {
        let keys = grouped.get(func.as_bytes());
        if readable {
            match keys {
                Some(ks) if !ks.is_empty() => {
                    out.extend_from_slice(func.as_bytes());
                    out.extend_from_slice(b" can be found on ");
                    append_quoted_list(&mut out, ks);
                    out.extend_from_slice(b".\n");
                }
                _ => {
                    out.extend_from_slice(func.as_bytes());
                    out.extend_from_slice(b" is not bound to any keys\n");
                }
            }
        } else {
            match keys {
                Some(ks) if !ks.is_empty() => {
                    for k in ks {
                        out.push(b'"');
                        out.extend_from_slice(k);
                        out.extend_from_slice(b"\": ");
                        out.extend_from_slice(func.as_bytes());
                        out.push(b'\n');
                    }
                }
                _ => {
                    out.extend_from_slice(b"# ");
                    out.extend_from_slice(func.as_bytes());
                    out.extend_from_slice(b" (not bound)\n");
                }
            }
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(())
}

fn print_macros<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    keymap: &SmallBytes,
    readable: bool,
) -> Result<(), VmError> {
    let Some(m) = state
        .zle_ref()
        .and_then(|z| z.bash_rl.as_deref())
        .and_then(|rl| rl.macros.get(keymap))
    else {
        return Ok(());
    };
    let mut out = Vec::new();
    for (seq, mac) in m {
        if readable {
            out.extend_from_slice(seq.as_bytes());
            out.extend_from_slice(b" outputs ");
            out.extend_from_slice(mac.as_bytes());
            out.push(b'\n');
        } else {
            out.push(b'"');
            out.extend_from_slice(seq.as_bytes());
            out.extend_from_slice(b"\": \"");
            out.extend_from_slice(mac.as_bytes());
            out.extend_from_slice(b"\"\n");
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(())
}

fn print_vars<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    readable: bool,
) -> Result<(), VmError> {
    let Some(rl) = state.zle_ref().and_then(|z| z.bash_rl.as_deref()) else {
        return Ok(());
    };
    let mut out = Vec::new();
    for (k, v) in &rl.vars {
        if readable {
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(b" is set to `");
            out.extend_from_slice(v.as_bytes());
            out.extend_from_slice(b"'\n");
        } else {
            out.extend_from_slice(b"set ");
            out.extend_from_slice(k.as_bytes());
            out.push(b' ');
            out.extend_from_slice(v.as_bytes());
            out.push(b'\n');
        }
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(())
}

fn print_x_bindings<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    keymap: &SmallBytes,
) -> Result<(), VmError> {
    let Some(m) = state
        .zle_ref()
        .and_then(|z| z.bash_rl.as_deref())
        .and_then(|rl| rl.x_bindings.get(keymap))
    else {
        return Ok(());
    };
    let mut out = Vec::new();
    for (seq, cmd) in m {
        out.push(b'"');
        out.extend_from_slice(seq.as_bytes());
        out.extend_from_slice(b"\" \"");
        out.extend_from_slice(cmd.as_bytes());
        out.extend_from_slice(b"\"\n");
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(())
}

fn query_function<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    keymap: &SmallBytes,
    func: &[u8],
) -> Result<bool, VmError> {
    if !is_known_function(func) {
        write_builtin_stderr(
            state,
            world,
            "bind",
            &format!("`{}': unknown function name", String::from_utf8_lossy(func)),
        );
        return Ok(false);
    }
    let keys: Vec<&[u8]> = state
        .zle_ref()
        .and_then(|z| z.bash_rl.as_deref())
        .and_then(|rl| rl.bindings.get(keymap))
        .map(|m| {
            m.iter()
                .filter(|(_, v)| v.as_bytes() == func)
                .map(|(k, _)| k.as_bytes())
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    out.extend_from_slice(func);
    if keys.is_empty() {
        out.extend_from_slice(b" is not bound to any keys.\n");
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(false);
    }
    out.extend_from_slice(b" can be invoked via ");
    append_quoted_list(&mut out, &keys);
    out.extend_from_slice(b".\n");
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(true)
}

fn append_quoted_list(out: &mut Vec<u8>, keys: &[&[u8]]) {
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(b", ");
        }
        out.push(b'"');
        out.extend_from_slice(k);
        out.push(b'"');
    }
}
