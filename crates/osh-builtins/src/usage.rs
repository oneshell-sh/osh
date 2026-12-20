//! The usage lines that Bash prints when a builtin cannot read its arguments.

use osh_core::{DialectId, ExitStatus, Fd};
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::util::write_all_fd;

/// The arguments of each builtin, sorted by its name.
#[rustfmt::skip]
const ARGUMENTS: &[(&str, &str)] = &[
    (".", "[-p path] filename [arguments]"),
    ("[", "arg... ]"),
    ("alias", "[-p] [name[=value] ... ]"),
    ("bg", "[job_spec ...]"),
    ("bind", "[-lpsvPSVX] [-m keymap] [-f filename] [-q name] [-u name] [-r keyseq] [-x keyseq:shell-command] [keyseq:readline-function or readline-command]"),
    ("break", "[n]"),
    ("builtin", "[shell-builtin [arg ...]]"),
    ("caller", "[expr]"),
    ("cd", "[-L|[-P [-e]]] [-@] [dir]"),
    ("command", "[-pVv] command [arg ...]"),
    ("compgen", "[-V varname] [-abcdefgjksuv] [-o option] [-A action] [-G globpat] [-W wordlist] [-F function] [-C command] [-X filterpat] [-P prefix] [-S suffix] [word]"),
    ("complete", "[-abcdefgjksuv] [-pr] [-DEI] [-o option] [-A action] [-G globpat] [-W wordlist] [-F function] [-C command] [-X filterpat] [-P prefix] [-S suffix] [name ...]"),
    ("compopt", "[-o|+o option] [-DEI] [name ...]"),
    ("continue", "[n]"),
    ("declare", "[-aAfFgiIlnrtux] [name[=value] ...] or declare -p [-aAfFilnrtux] [name ...]"),
    ("dirs", "[-clpv] [+N] [-N]"),
    ("disown", "[-h] [-ar] [jobspec ... | pid ...]"),
    ("echo", "[-neE] [arg ...]"),
    ("enable", "[-a] [-dnps] [-f filename] [name ...]"),
    ("eval", "[arg ...]"),
    ("exec", "[-cl] [-a name] [command [argument ...]] [redirection ...]"),
    ("exit", "[n]"),
    ("export", "[-fn] [name[=value] ...] or export -p [-f]"),
    ("fc", "[-e ename] [-lnr] [first] [last] or fc -s [pat=rep] [command]"),
    ("fg", "[job_spec]"),
    ("getopts", "optstring name [arg ...]"),
    ("hash", "[-lr] [-p pathname] [-dt] [name ...]"),
    ("help", "[-dms] [pattern ...]"),
    ("history", "[-c] [-d offset] [n] or history -anrw [filename] or history -ps arg [arg...]"),
    ("jobs", "[-lnprs] [jobspec ...] or jobs -x command [args]"),
    ("kill", "[-s sigspec | -n signum | -sigspec] pid | jobspec ... or kill -l [sigspec]"),
    ("let", "arg [arg ...]"),
    ("local", "[option] name[=value] ..."),
    ("logout", "[n]"),
    ("mapfile", "[-d delim] [-n count] [-O origin] [-s count] [-t] [-u fd] [-C callback] [-c quantum] [array]"),
    ("popd", "[-n] [+N | -N]"),
    ("printf", "[-v var] format [arguments]"),
    ("pushd", "[-n] [+N | -N | dir]"),
    ("pwd", "[-LP]"),
    ("read", "[-Eers] [-a array] [-d delim] [-i text] [-n nchars] [-N nchars] [-p prompt] [-t timeout] [-u fd] [name ...]"),
    ("readarray", "[-d delim] [-n count] [-O origin] [-s count] [-t] [-u fd] [-C callback] [-c quantum] [array]"),
    ("readonly", "[-aAf] [name[=value] ...] or readonly -p"),
    ("return", "[n]"),
    ("set", "[-abefhkmnptuvxBCEHPT] [-o option-name] [--] [-] [arg ...]"),
    ("shift", "[n]"),
    ("shopt", "[-pqsu] [-o] [optname ...]"),
    ("source", "[-p path] filename [arguments]"),
    ("suspend", "[-f]"),
    ("test", "[expr]"),
    ("times", ""),
    ("trap", "[-Plp] [[action] signal_spec ...]"),
    ("type", "[-afptP] name [name ...]"),
    ("typeset", "[-aAfFgiIlnrtux] name[=value] ... or typeset -p [-aAfFilnrtux] [name ...]"),
    ("ulimit", "[-SHabcdefiklmnpqrstuvxPRT] [limit]"),
    ("umask", "[-p] [-S] [mode]"),
    ("unalias", "[-a] name [name ...]"),
    ("unset", "[-f] [-v] [-n] [name ...]"),
    ("wait", "[-fn] [-p var] [id ...]"),
];

/// Prints how to use `builtin`, which Zsh never does, and returns the status of a usage error.
pub(crate) fn report_usage<W: OsWorld>(
    builtin: &str,
    state: &ShellState,
    world: &mut W,
) -> ExitStatus {
    if state.core.options.dialect == DialectId::Zsh {
        return ExitStatus::FAILURE;
    }
    if let Ok(at) = ARGUMENTS.binary_search_by_key(&builtin, |entry| entry.0) {
        let text = format!("{builtin}: usage: {builtin} {}\n", ARGUMENTS[at].1);
        let _ = write_all_fd(world, Fd::STDERR, text.as_bytes());
    }
    ExitStatus::MISUSE
}

#[cfg(test)]
mod tests {
    #[test]
    fn builtins_are_sorted() {
        assert!(super::ARGUMENTS.is_sorted_by(|a, b| a.0 < b.0));
    }
}
