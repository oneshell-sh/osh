//! Bash `help [-dms] [pattern ...]` builtin.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{write_all_fd, write_builtin_stderr};

struct HelpTopic {
    name: &'static str,
    synopsis: &'static str,
    short_desc: &'static str,
    desc: &'static str,
}

const TOPICS: &[HelpTopic] = &[
    HelpTopic {
        name: "!",
        synopsis: "! PIPELINE",
        short_desc: "Negate pipeline status.",
        desc: "    Negate the exit status of a pipeline.",
    },
    HelpTopic {
        name: "job_spec",
        synopsis: "job_spec [&]",
        short_desc: "Resume a job.",
        desc: "    Resume a stopped or background job.",
    },
    HelpTopic {
        name: "((",
        synopsis: "(( expression ))",
        short_desc: "Evaluate arithmetic expression.",
        desc: "    Evaluate an arithmetic expression.",
    },
    HelpTopic {
        name: ".",
        synopsis: ". [-p path] filename [arguments]",
        short_desc: "Execute commands from a file in the current shell.",
        desc: "    Execute commands from a file in the current shell.",
    },
    HelpTopic {
        name: ":",
        synopsis: ":",
        short_desc: "Null command.",
        desc: "    Null command.\n    \n    No effect; the command does nothing.\n    \n    Exit Status:\n    Always succeeds.",
    },
    HelpTopic {
        name: "[",
        synopsis: "[ arg... ]",
        short_desc: "Evaluate conditional expression.",
        desc: "    This is a synonym for the \"test\" builtin, but the last argument must\n    be a literal `]', to match the opening `['.",
    },
    HelpTopic {
        name: "[[",
        synopsis: "[[ expression ]]",
        short_desc: "Execute conditional command.",
        desc: "    Returns a status of 0 or 1 depending on the evaluation of the conditional\n    expression.",
    },
    HelpTopic {
        name: "alias",
        synopsis: "alias [-p] [name[=value] ... ]",
        short_desc: "Define or display aliases.",
        desc: "    Define or display aliases.",
    },
    HelpTopic {
        name: "bg",
        synopsis: "bg [job_spec ...]",
        short_desc: "Move jobs to the background.",
        desc: "    Place the jobs identified by each JOB_SPEC in the background.",
    },
    HelpTopic {
        name: "bind",
        synopsis: "bind [-lpsvPSVX] [-m keymap] [-f filename] [-q name] [-u name] [-r keyseq] [-x keyseq:shell-command] [keyseq:readline-function or readline-command]",
        short_desc: "Set Readline key bindings and variables.",
        desc: "    Bind a key sequence to a Readline function or a macro, or set a\n    Readline variable.",
    },
    HelpTopic {
        name: "break",
        synopsis: "break [n]",
        short_desc: "Exit for, while, or until loops.",
        desc: "    Exit from a FOR, WHILE or UNTIL loop.",
    },
    HelpTopic {
        name: "builtin",
        synopsis: "builtin [shell-builtin [arg ...]]",
        short_desc: "Execute shell builtins.",
        desc: "    Execute SHELL-BUILTIN with arguments ARGs without performing command\n    lookup.",
    },
    HelpTopic {
        name: "caller",
        synopsis: "caller [expr]",
        short_desc: "Return the context of the current subroutine call.",
        desc: "    Returns the context of any active subroutine call.",
    },
    HelpTopic {
        name: "case",
        synopsis: "case WORD in [PATTERN [| PATTERN]...) COMMANDS ;;]... esac",
        short_desc: "Execute commands based on pattern matching.",
        desc: "    Selectively execute COMMANDS based upon WORD matching PATTERN.",
    },
    HelpTopic {
        name: "cd",
        synopsis: "cd [-L|[-P [-e]]] [-@] [dir]",
        short_desc: "Change the shell working directory.",
        desc: "    Change the current directory to DIR.",
    },
    HelpTopic {
        name: "command",
        synopsis: "command [-pVv] command [arg ...]",
        short_desc: "Execute a simple command or display information about commands.",
        desc: "    Runs COMMAND with ARGS suppressing shell function lookup, or display\n    information about the specified COMMANDs.",
    },
    HelpTopic {
        name: "compgen",
        synopsis: "compgen [-V varname] [-abcdefgjksuv] [-o option] [-A action] [-G globpat] [-W wordlist] [-F function] [-C command] [-X filterpat] [-P prefix] [-S suffix] [word]",
        short_desc: "Display possible completions depending on the options.",
        desc: "    Generate possible completion matches for WORD according to the options.",
    },
    HelpTopic {
        name: "complete",
        synopsis: "complete [-abcdefgjksuv] [-pr] [-DEI] [-o option] [-A action] [-G globpat] [-W wordlist] [-F function] [-C command] [-X filterpat] [-P prefix] [-S suffix] [name ...]",
        short_desc: "Specify how arguments are to be completed by Readline.",
        desc: "    For each NAME, specify how arguments are to be completed.",
    },
    HelpTopic {
        name: "compopt",
        synopsis: "compopt [-o|+o option] [-DEI] [name ...]",
        short_desc: "Modify or display completion options.",
        desc: "    Modify completion options for each NAME, or display options if no NAME.",
    },
    HelpTopic {
        name: "continue",
        synopsis: "continue [n]",
        short_desc: "Resume for, while, or until loops.",
        desc: "    Resume the next iteration of the enclosing FOR, WHILE or UNTIL loop.",
    },
    HelpTopic {
        name: "coproc",
        synopsis: "coproc [NAME] command [redirections]",
        short_desc: "Create a coprocess.",
        desc: "    Execute a command asynchronously in a coprocess.",
    },
    HelpTopic {
        name: "declare",
        synopsis: "declare [-aAfFgiIlnrtux] [name[=value] ...] or declare -p [-aAfFilnrtux] [name ...]",
        short_desc: "Set variable values and attributes.",
        desc: "    Declare variables and give them attributes.",
    },
    HelpTopic {
        name: "dirs",
        synopsis: "dirs [-clpv] [+N] [-N]",
        short_desc: "Display directory stack.",
        desc: "    Display the list of currently remembered directories.",
    },
    HelpTopic {
        name: "disown",
        synopsis: "disown [-h] [-ar] [jobspec ... | pid ...]",
        short_desc: "Remove jobs from current shell.",
        desc: "    Remove each JOBSPEC argument from the table of active jobs.",
    },
    HelpTopic {
        name: "echo",
        synopsis: "echo [-neE] [arg ...]",
        short_desc: "Write arguments to the standard output.",
        desc: "    Display the ARGs, separated by a single space character and followed by a\n    newline, on the standard output.",
    },
    HelpTopic {
        name: "enable",
        synopsis: "enable [-a] [-dnps] [-f filename] [name ...]",
        short_desc: "Enable and disable shell builtins.",
        desc: "    Enable and disable builtin shell commands.",
    },
    HelpTopic {
        name: "eval",
        synopsis: "eval [arg ...]",
        short_desc: "Execute arguments as a shell command.",
        desc: "    Combine ARGs into a single string, use the result as input to the shell,\n    and execute the resulting commands.",
    },
    HelpTopic {
        name: "exec",
        synopsis: "exec [-cl] [-a name] [command [argument ...]] [redirection ...]",
        short_desc: "Replace the shell with the given command.",
        desc: "    Replace the shell with the given command.",
    },
    HelpTopic {
        name: "exit",
        synopsis: "exit [n]",
        short_desc: "Exit the shell.",
        desc: "    Exits the shell with a status of N.",
    },
    HelpTopic {
        name: "export",
        synopsis: "export [-fn] [name[=value] ...] or export -p [-f]",
        short_desc: "Set export attribute for shell variables.",
        desc: "    Marks each NAME for automatic export to the environment of subsequently\n    executed commands.",
    },
    HelpTopic {
        name: "false",
        synopsis: "false",
        short_desc: "Return an unsuccessful result.",
        desc: "    Return an exit status of 1.",
    },
    HelpTopic {
        name: "fc",
        synopsis: "fc [-e ename] [-lnr] [first] [last] or fc -s [pat=rep] [command]",
        short_desc: "Display or execute commands from the history list.",
        desc: "    fc is used to list or edit and re-execute commands from the history list.",
    },
    HelpTopic {
        name: "fg",
        synopsis: "fg [job_spec]",
        short_desc: "Move job to the foreground.",
        desc: "    Place the job identified by JOB_SPEC in the foreground, making it the\n    current job.",
    },
    HelpTopic {
        name: "for",
        synopsis: "for NAME [in WORDS ... ] ; do COMMANDS; done",
        short_desc: "Execute commands for each member in a list.",
        desc: "    The `for' loop executes a sequence of commands for each member in a\n    list of items.",
    },
    HelpTopic {
        name: "for ((",
        synopsis: "for (( exp1; exp2; exp3 )); do COMMANDS; done",
        short_desc: "Arithmetic for loop.",
        desc: "    Equivalent to the C `for' loop.",
    },
    HelpTopic {
        name: "function",
        synopsis: "function name { COMMANDS ; } or name () { COMMANDS ; }",
        short_desc: "Define shell function.",
        desc: "    Create a shell function named NAME.",
    },
    HelpTopic {
        name: "getopts",
        synopsis: "getopts optstring name [arg ...]",
        short_desc: "Parse option arguments.",
        desc: "    Getopts is used by shell procedures to parse positional parameters as\n    options.",
    },
    HelpTopic {
        name: "hash",
        synopsis: "hash [-lr] [-p pathname] [-dt] [name ...]",
        short_desc: "Remember or display program locations.",
        desc: "    Determine and remember the full pathname of each command NAME.",
    },
    HelpTopic {
        name: "help",
        synopsis: "help [-dms] [pattern ...]",
        short_desc: "Display information about builtin commands.",
        desc: "    Displays brief summaries of builtin commands.",
    },
    HelpTopic {
        name: "history",
        synopsis: "history [-c] [-d offset] [n] or history -anrw [filename] or history -ps arg [arg...]",
        short_desc: "Display or manipulate the history list.",
        desc: "    Display the history list with line numbers, prefixing each modified\n    entry with a `*'.  An argument of N lists only the last N lines.",
    },
    HelpTopic {
        name: "if",
        synopsis: "if COMMANDS; then COMMANDS; [ elif COMMANDS; then COMMANDS; ]... [ else COMMANDS; ] fi",
        short_desc: "Execute commands based on conditional.",
        desc: "    The `if' conditional executes a sequence of commands.",
    },
    HelpTopic {
        name: "jobs",
        synopsis: "jobs [-lnprs] [jobspec ...] or jobs -x command [args]",
        short_desc: "Display status of jobs.",
        desc: "    Lists the active jobs.",
    },
    HelpTopic {
        name: "kill",
        synopsis: "kill [-s sigspec | -n signum | -sigspec] pid | jobspec ... or kill -l [sigspec]",
        short_desc: "Send a signal to a job.",
        desc: "    Send the processes identified by PID or JOBSPEC the signal named by\n    SIGSPEC or SIGNUM.",
    },
    HelpTopic {
        name: "let",
        synopsis: "let arg [arg ...]",
        short_desc: "Evaluate arithmetic expressions.",
        desc: "    Evaluate each ARG as an arithmetic expression.",
    },
    HelpTopic {
        name: "local",
        synopsis: "local [option] name[=value] ...",
        short_desc: "Define local variables.",
        desc: "    Create a local variable called NAME, and give it VALUE.",
    },
    HelpTopic {
        name: "logout",
        synopsis: "logout [n]",
        short_desc: "Exit a login shell.",
        desc: "    Exits a login shell with exit status N.",
    },
    HelpTopic {
        name: "mapfile",
        synopsis: "mapfile [-d delim] [-n count] [-O origin] [-s count] [-t] [-u fd] [-C callback] [-c quantum] [array]",
        short_desc: "Read lines from the standard input into an indexed array variable.",
        desc: "    Read lines from the standard input into the indexed array variable ARRAY.",
    },
    HelpTopic {
        name: "popd",
        synopsis: "popd [-n] [+N | -N]",
        short_desc: "Remove directories from stack.",
        desc: "    Removes entries from the directory stack.",
    },
    HelpTopic {
        name: "printf",
        synopsis: "printf [-v var] format [arguments]",
        short_desc: "Formats and prints data.",
        desc: "    Write the formatted ARGs to the standard output under the control of the\n    FORMAT.",
    },
    HelpTopic {
        name: "pushd",
        synopsis: "pushd [-n] [+N | -N | dir]",
        short_desc: "Add directories to stack.",
        desc: "    Adds a directory to the top of the directory stack, or rotates\n    the stack, making the new top of the stack the current working\n    directory.",
    },
    HelpTopic {
        name: "pwd",
        synopsis: "pwd [-LP]",
        short_desc: "Print the name of the current working directory.",
        desc: "    Print the absolute pathname of the current working directory.",
    },
    HelpTopic {
        name: "read",
        synopsis: "read [-Eers] [-a array] [-d delim] [-i text] [-n nchars] [-N nchars] [-p prompt] [-t timeout] [-u fd] [name ...]",
        short_desc: "Read a line from the standard input, or from a file descriptor.",
        desc: "    One line is read from the standard input, or from the file descriptor FD.",
    },
    HelpTopic {
        name: "readarray",
        synopsis: "readarray [-d delim] [-n count] [-O origin] [-s count] [-t] [-u fd] [-C callback] [-c quantum] [array]",
        short_desc: "Read lines from a file into an array variable.",
        desc: "    A synonym for `mapfile'.",
    },
    HelpTopic {
        name: "readonly",
        synopsis: "readonly [-aAf] [name[=value] ...] or readonly -p",
        short_desc: "Mark shell variables as unchangeable.",
        desc: "    Mark each NAME as read-only; the values of these NAMEs may not be\n    changed by subsequent assignment.",
    },
    HelpTopic {
        name: "return",
        synopsis: "return [n]",
        short_desc: "Return from a shell function.",
        desc: "    Causes a function or sourced script to exit with the return value\n    specified by N.",
    },
    HelpTopic {
        name: "select",
        synopsis: "select NAME [in WORDS ... ;] do COMMANDS; done",
        short_desc: "Select words from a list and execute commands.",
        desc: "    The `select' construct generates a menu from a list of words.",
    },
    HelpTopic {
        name: "set",
        synopsis: "set [-abefhkmnptuvxBCEHPT] [-o option-name] [--] [-] [arg ...]",
        short_desc: "Set or unset values of shell options and positional parameters.",
        desc: "    Change the value of shell attributes and positional parameters.",
    },
    HelpTopic {
        name: "shift",
        synopsis: "shift [n]",
        short_desc: "Shift positional parameters.",
        desc: "    Shift positional parameters.\n    \n    Rename the positional parameters $N+1,$N+2 ... to $1,$2 ...  If N is\n    not given, it is assumed to be 1.\n    \n    Exit Status:\n    Returns success unless N is negative or greater than $#.",
    },
    HelpTopic {
        name: "shopt",
        synopsis: "shopt [-pqsu] [-o] [optname ...]",
        short_desc: "Set and unset shell options.",
        desc: "    Toggle the values of settings controlling optional shell behavior.",
    },
    HelpTopic {
        name: "source",
        synopsis: "source [-p path] filename [arguments]",
        short_desc: "Execute commands from a file in the current shell.",
        desc: "    Read and execute commands from FILENAME in the current shell.",
    },
    HelpTopic {
        name: "suspend",
        synopsis: "suspend [-f]",
        short_desc: "Suspend shell execution.",
        desc: "    Suspend the execution of this shell until it receives a SIGCONT signal.",
    },
    HelpTopic {
        name: "test",
        synopsis: "test [expr]",
        short_desc: "Evaluate conditional expression.",
        desc: "    Exits with a status of 0 (true) or 1 (false) depending on the evaluation of\n    EXPR.",
    },
    HelpTopic {
        name: "time",
        synopsis: "time [-p] pipeline",
        short_desc: "Time the pipeline execution.",
        desc: "    Execute PIPELINE and print a summary of the real time, user CPU time,\n    and system CPU time spent in executing PIPELINE when it terminates.",
    },
    HelpTopic {
        name: "times",
        synopsis: "times",
        short_desc: "Print process times.",
        desc: "    Print the accumulated user and system times for the shell and all of its\n    child processes.",
    },
    HelpTopic {
        name: "trap",
        synopsis: "trap [-Plp] [[action] signal_spec ...]",
        short_desc: "Trap signals and other events.",
        desc: "    Specify commands to be executed when a signal is received.",
    },
    HelpTopic {
        name: "true",
        synopsis: "true",
        short_desc: "Return a successful result.",
        desc: "    Return an exit status of 0.",
    },
    HelpTopic {
        name: "type",
        synopsis: "type [-afptP] name [name ...]",
        short_desc: "Display information about command type.",
        desc: "    For each NAME, indicate how it would be interpreted if used as a\n    command name.",
    },
    HelpTopic {
        name: "typeset",
        synopsis: "typeset [-aAfFgiIlnrtux] name[=value] ... or typeset -p [-aAfFilnrtux] [name ...]",
        short_desc: "Set variable values and attributes.",
        desc: "    Obsolete.  See `declare'.",
    },
    HelpTopic {
        name: "ulimit",
        synopsis: "ulimit [-SHabcdefiklmnpqrstuvxPRT] [limit]",
        short_desc: "Modify shell resource limits.",
        desc: "    Provides control over the resources available to the shell and to\n    processes it starts.",
    },
    HelpTopic {
        name: "umask",
        synopsis: "umask [-p] [-S] [mode]",
        short_desc: "Display or set file mode mask.",
        desc: "    Sets the user file-creation mask to MODE.",
    },
    HelpTopic {
        name: "unalias",
        synopsis: "unalias [-a] name [name ...]",
        short_desc: "Remove each NAME from the list of defined aliases.",
        desc: "    Remove each NAME from the list of defined aliases.",
    },
    HelpTopic {
        name: "unset",
        synopsis: "unset [-f] [-v] [-n] [name ...]",
        short_desc: "Unset values and attributes of shell variables and functions.",
        desc: "    For each NAME, remove the corresponding variable or function.",
    },
    HelpTopic {
        name: "until",
        synopsis: "until COMMANDS; do COMMANDS-2; done",
        short_desc: "Execute commands as long as a test does not succeed.",
        desc: "    Expand and execute COMMANDS-2 as long as the final command in the\n    `until' COMMANDS has an exit status which is not zero.",
    },
    HelpTopic {
        name: "variables",
        synopsis: "variables - Names and meanings of some shell variables",
        short_desc: "Common shell variables.",
        desc: "    Common shell variables.",
    },
    HelpTopic {
        name: "wait",
        synopsis: "wait [-fn] [-p var] [id ...]",
        short_desc: "Wait for job completion and return exit status.",
        desc: "    Wait for each specified process and return its termination status.",
    },
    HelpTopic {
        name: "while",
        synopsis: "while COMMANDS; do COMMANDS-2; done",
        short_desc: "Execute commands as long as a test succeeds.",
        desc: "    Expand and execute COMMANDS-2 as long as the final command in the\n    `while' COMMANDS has an exit status which is zero.",
    },
    HelpTopic {
        name: "{",
        synopsis: "{ COMMANDS ; }",
        short_desc: "Group commands as a unit.",
        desc: "    Execute a command list in the current shell environment.",
    },
];

fn format_col(s: &str) -> String {
    if s.len() > 38 {
        format!("{}>", &s[..37])
    } else {
        format!("{s:<38}")
    }
}

fn show_help_list<W: OsWorld>(state: &ShellState, world: &mut W) -> Result<(), VmError> {
    let mut out = String::from(
        "GNU bash, version 5.3.0(1)-release (x86_64-pc-linux-gnu)\n\
         These shell commands are defined internally.  Type `help' to see this list.\n\
         Type `help name' to find out more about the function `name'.\n\
         Use `info bash' to find out more about the shell in general.\n\
         Use `man -k' or `info' to find out more about commands not in this list.\n\n\
         A star (*) next to a name means that the command is disabled.\n\n",
    );
    let half = TOPICS.len().div_ceil(2);
    for (i, left) in TOPICS.iter().enumerate().take(half) {
        let lmark = if state.core.disabled_builtins.contains(left.name.as_bytes()) {
            '*'
        } else {
            ' '
        };
        if let Some(right) = TOPICS.get(i + half) {
            let rmark = if state.core.disabled_builtins.contains(right.name.as_bytes()) {
                '*'
            } else {
                ' '
            };
            let rsyn = if right.synopsis.len() > 36 {
                let take = if right.synopsis.len() == 37 { 35 } else { 36 };
                format!("{}>", &right.synopsis[..take])
            } else {
                right.synopsis.to_owned()
            };
            out.push_str(&format!(
                "{lmark}{} {rmark}{rsyn}\n",
                format_col(left.synopsis)
            ));
        } else {
            out.push_str(&format!("{lmark}{}\n", left.synopsis));
        }
    }
    write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
    Ok(())
}

pub(crate) fn help_topic_names() -> impl Iterator<Item = &'static str> {
    TOPICS.iter().map(|t| match t.name {
        "job_spec" => "%",
        "((" => "(( ... ))",
        "[[" => "[[ ... ]]",
        "{" => "{ ... }",
        other => other,
    })
}

/// Bash `help [-dms] [pattern ...]`
pub(crate) fn builtin_help<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut short_desc = false;
    let mut manpage = false;
    let mut synopsis_only = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'd' => short_desc = true,
            b'm' => manpage = true,
            b's' => synopsis_only = true,
            _ => return Ok(fp.bad_option(state, world, "help", c)),
        }
    }
    let rest = fp.rest();
    if rest.is_empty() {
        if let Err(err) = show_help_list(state, world) {
            if matches!(err, VmError::Sys(ref s) if s.is_bad_fd()) {
                return Ok(ExitStatus::SUCCESS);
            }
            return Err(err);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let opts = PatternOpts::of(&state.syntax_view(), false);
    let mut found_any = false;
    for pat_arg in rest {
        let raw = pat_arg.as_bytes();
        let has_glob = raw.iter().any(|&b| matches!(b, b'*' | b'?' | b'['));
        let pat = compile_pattern_bytes(raw, opts);
        let mut matches: Vec<&HelpTopic> = TOPICS
            .iter()
            .filter(|t| {
                if has_glob {
                    pat.is_match(t.name.as_bytes())
                } else {
                    t.name.as_bytes().starts_with(raw)
                }
            })
            .collect();
        if matches.is_empty() {
            let s = String::from_utf8_lossy(raw);
            write_builtin_stderr(
                state,
                world,
                "help",
                &format!(
                    "no help topics match `{s}'.  Try `help help' or `man -k {s}' or `info {s}'."
                ),
            );
            continue;
        }
        if !has_glob && let Some(exact) = matches.iter().copied().find(|t| t.name.as_bytes() == raw)
        {
            matches = vec![exact];
        }
        if matches.len() > 1 && !has_glob && !short_desc && !manpage && !synopsis_only {
            matches.sort_by_key(|t| t.name);
        }
        if matches.len() > 1 && !short_desc && !manpage && !synopsis_only {
            let mut msg = format!(
                "Shell commands matching keyword `{}'\n\n",
                String::from_utf8_lossy(raw)
            );
            for t in &matches {
                msg.push_str(&format!("{}: {}\n", t.name, t.synopsis));
            }
            write_all_fd(world, Fd::STDOUT, msg.as_bytes())?;
            found_any = true;
            continue;
        }
        if has_glob && matches.len() > 1 && synopsis_only {
            let mut header = format!(
                "Shell commands matching keyword `{}'\n\n",
                String::from_utf8_lossy(raw)
            );
            for t in &matches {
                header.push_str(&format!("{}: {}\n", t.name, t.synopsis));
            }
            write_all_fd(world, Fd::STDOUT, header.as_bytes())?;
            found_any = true;
            continue;
        }
        for t in matches {
            found_any = true;
            let text = if short_desc {
                format!("{} - {}\n", t.name, t.short_desc)
            } else if synopsis_only {
                format!("{}: {}\n", t.name, t.synopsis)
            } else if manpage {
                format!(
                    "NAME\n    {} - {}\n\nSYNOPSIS\n    {}\n\nDESCRIPTION\n{}\n\nSEE ALSO\n    bash(1)\n\nIMPLEMENTATION\n    Copyright (C) 2025 Free Software Foundation, Inc.\n\n",
                    t.name, t.short_desc, t.synopsis, t.desc
                )
            } else {
                format!("{}: {}\n{}\n", t.name, t.synopsis, t.desc)
            };
            write_all_fd(world, Fd::STDOUT, text.as_bytes())?;
        }
    }
    Ok(if found_any {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    })
}

/// Handles Bash `--help` on `internal_getopt`-backed builtins (`shift --help`, etc.),
/// printing the topic entry to stdout and returning status `2`.
pub(crate) fn try_bash_builtin_help<W: OsWorld>(
    name: &[u8],
    args: &[SmallBytes],
    _state: &ShellState,
    world: &mut W,
) -> Result<Option<ExitStatus>, VmError> {
    if !args.first().is_some_and(|a| a.as_bytes() == b"--help") {
        return Ok(None);
    }
    let Some(topic) = TOPICS.iter().find(|t| t.name.as_bytes() == name) else {
        return Ok(None);
    };
    let text = format!("{}: {}\n{}\n", topic.name, topic.synopsis, topic.desc);
    write_all_fd(world, Fd::STDOUT, text.as_bytes())?;
    Ok(Some(ExitStatus::MISUSE))
}
