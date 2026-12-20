//! Names of signals.

use osh_core::{DialectId, Signal};

/// Real-time signals. macOS has none.
const REAL_TIME: std::ops::Range<i32> = if cfg!(target_os = "macos") {
    32..32
} else {
    34..65
};
const SIGRTMIN: i32 = REAL_TIME.start;
const SIGRTMAX: i32 = REAL_TIME.end - 1;

/// Parses a signal number, or a name with or without `SIG`.
#[must_use]
pub(crate) fn parse_signal(spec: &str) -> Option<Signal> {
    if let Ok(number) = spec.parse::<i32>() {
        return (0..=SIGRTMAX).contains(&number).then_some(Signal(number));
    }
    let upper = spec.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    let real_time = |number| REAL_TIME.contains(&number).then_some(Signal(number));
    match name {
        "RTMIN" => real_time(SIGRTMIN),
        "RTMAX" => real_time(SIGRTMAX),
        _ if name.starts_with("RTM") => {
            let number = if let Some(offset) = name.strip_prefix("RTMIN+") {
                SIGRTMIN + offset.parse::<u8>().map(i32::from).ok()?
            } else {
                let offset = name.strip_prefix("RTMAX-")?;
                SIGRTMAX - offset.parse::<u8>().map(i32::from).ok()?
            };
            real_time(number)
        }
        _ => Signal::from_name(name.as_bytes()),
    }
}

/// The name of `signal` without `SIG`. Real-time signals are named from the nearer end of their
/// range.
#[must_use]
pub(crate) fn signal_name(signal: Signal, dialect: DialectId) -> Option<String> {
    if signal == Signal::IO && dialect == DialectId::Zsh && cfg!(target_os = "linux") {
        return Some("POLL".to_owned());
    }
    if let Some(name) = signal.name() {
        return Some(name.to_owned());
    }
    if !REAL_TIME.contains(&signal.0) {
        return None;
    }
    let (above_min, below_max) = (signal.0 - SIGRTMIN, SIGRTMAX - signal.0);
    match (above_min, below_max) {
        (0, _) => Some("RTMIN".to_owned()),
        (_, 0) => Some("RTMAX".to_owned()),
        (1.., 1..) if above_min <= below_max => Some(format!("RTMIN+{above_min}")),
        (1.., 1..) => Some(format!("RTMAX-{below_max}")),
        _ => None,
    }
}

/// Every signal that has a name, in order.
pub(crate) fn named_signals(dialect: DialectId) -> impl Iterator<Item = (Signal, String)> {
    (1..=SIGRTMAX)
        .map(Signal)
        .filter_map(move |signal| Some((signal, signal_name(signal, dialect)?)))
}

/// The table that `trap -l` and `kill -l` print in Bash.
pub(crate) fn bash_signal_table() -> String {
    let mut out = String::new();
    for (i, (signal, name)) in named_signals(DialectId::Bash).enumerate() {
        if i > 0 {
            out.push(if i % 5 == 0 { '\n' } else { '\t' });
        }
        out += &format!("{:2}) SIG{name}", signal.0);
    }
    out + "\t\n"
}

/// The table that `kill -L` prints in Zsh.
pub(crate) fn zsh_signal_table() -> String {
    let mut out = String::new();
    for (i, (signal, name)) in named_signals(DialectId::Zsh).enumerate() {
        if i > 0 {
            out.push(if i % 5 == 0 { '\n' } else { ' ' });
        }
        out += &format!("{:2}) {name:<10}", signal.0);
    }
    out.truncate(out.trim_end().len());
    out + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_parses_back_to_its_signal() {
        for dialect in [DialectId::Zsh, DialectId::Bash] {
            for (signal, name) in named_signals(dialect) {
                assert_eq!(parse_signal(&name), Some(signal), "{name}");
                assert_eq!(parse_signal(&format!("sig{name}")), Some(signal), "{name}");
            }
        }
        assert_eq!(parse_signal("RTMIN+31"), None);
        assert_eq!(parse_signal("65"), None);
    }
}
