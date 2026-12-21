//! Zsh `zsh/zprof` module builtin (`zprof`).

use std::fmt::Write as _;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::{ShellState, ZprofState};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::util::{write_all_fd, write_builtin_stderr};

const HEADER: &str = "num  calls                time                       self            name\n";
const DIVIDER: &str =
    "-----------------------------------------------------------------------------------\n";

/// `zprof [-c]`
pub(crate) fn builtin_zprof<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut clear = false;
    let mut end_opts = false;
    for arg in args {
        let bytes = arg.as_bytes();
        if !end_opts && bytes == b"--" {
            end_opts = true;
            continue;
        }
        if !end_opts && bytes.starts_with(b"-") && bytes.len() > 1 {
            for &ch in &bytes[1..] {
                if ch == b'c' {
                    clear = true;
                } else {
                    let ch_disp = char::from(ch);
                    write_builtin_stderr(state, world, "zprof", &format!("bad option: -{ch_disp}"));
                    return Ok(ExitStatus::FAILURE);
                }
            }
            continue;
        }
        write_builtin_stderr(state, world, "zprof", "too many arguments");
        return Ok(ExitStatus::FAILURE);
    }

    if clear {
        if let Some(ref mut zp) = state.session.zprof {
            zp.reset();
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let report = match state.session.zprof.as_deref() {
        Some(zp) if !zp.funcs.is_empty() => format_report(zp),
        _ => format!("{HEADER}{DIVIDER}"),
    };
    write_all_fd(world, Fd::STDOUT, report.as_bytes())?;
    Ok(ExitStatus::SUCCESS)
}

fn ns_to_ms(ns: u64) -> f64 {
    ns as f64 / 1_000_000.0
}

fn avg_ms(ns: u64, calls: u64) -> f64 {
    if calls > 0 {
        ns_to_ms(ns) / calls as f64
    } else {
        0.0
    }
}

fn pct(ns: u64, grand_total_ns: u64) -> f64 {
    if grand_total_ns > 0 {
        ns as f64 * 100.0 / grand_total_ns as f64
    } else {
        0.0
    }
}

fn write_summary_row(
    out: &mut String,
    num: usize,
    name: &SmallBytes,
    calls: u64,
    total_ns: u64,
    self_ns: u64,
    grand_total_ns: u64,
) {
    let name_s = String::from_utf8_lossy(name.as_bytes());
    let _ = writeln!(
        out,
        "{num:2}) {calls:5} {total_ms:12.2} {avg_total:8.2} {total_pct:7.2}% {self_ms:10.2} {avg_self:8.2} {self_pct:7.2}%  {name_s}",
        total_ms = ns_to_ms(total_ns),
        avg_total = avg_ms(total_ns, calls),
        total_pct = pct(total_ns, grand_total_ns),
        self_ms = ns_to_ms(self_ns),
        avg_self = avg_ms(self_ns, calls),
        self_pct = pct(self_ns, grand_total_ns),
    );
}

fn write_arc_row(
    out: &mut String,
    arc: &osh_state::ZprofArcStats,
    target_calls: u64,
    grand_total_ns: u64,
    peer: &SmallBytes,
    peer_num: usize,
) {
    let ratio = format!("{}/{target_calls}", arc.calls);
    let peer_s = String::from_utf8_lossy(peer.as_bytes());
    let _ = writeln!(
        out,
        "      {ratio:<9}{total_ms:7.2} {avg_total:8.2} {total_pct:7.2}% {self_ms:10.2} {avg_self:8.2}           {peer_s} [{peer_num}]",
        total_ms = ns_to_ms(arc.total_ns),
        avg_total = avg_ms(arc.total_ns, arc.calls),
        total_pct = pct(arc.total_ns, grand_total_ns),
        self_ms = ns_to_ms(arc.self_ns),
        avg_self = avg_ms(arc.self_ns, arc.calls),
    );
}

fn format_report(zp: &ZprofState) -> String {
    let grand_total_ns: u64 = zp
        .funcs
        .values()
        .fold(0u64, |acc, s| acc.saturating_add(s.self_ns));

    let mut summary: Vec<(&SmallBytes, &osh_state::ZprofFuncStats)> = zp.funcs.iter().collect();
    summary.sort_by(|(na, a), (nb, b)| {
        b.self_ns
            .cmp(&a.self_ns)
            .then_with(|| b.total_ns.cmp(&a.total_ns))
            .then_with(|| b.calls.cmp(&a.calls))
            .then_with(|| na.cmp(nb))
    });

    let mut out = String::new();
    out.push_str(HEADER);
    out.push_str(DIVIDER);

    let mut num_by_name: FxHashMap<&[u8], usize> = FxHashMap::default();
    for (idx, (name, stats)) in summary.iter().enumerate() {
        let num = idx + 1;
        num_by_name.insert(name.as_bytes(), num);
        write_summary_row(
            &mut out,
            num,
            name,
            stats.calls,
            stats.total_ns,
            stats.self_ns,
            grand_total_ns,
        );
    }

    let mut graph_order: Vec<(&SmallBytes, &osh_state::ZprofFuncStats)> = zp.funcs.iter().collect();
    graph_order.sort_by(|(na, a), (nb, b)| {
        b.total_ns
            .cmp(&a.total_ns)
            .then_with(|| b.self_ns.cmp(&a.self_ns))
            .then_with(|| b.calls.cmp(&a.calls))
            .then_with(|| na.cmp(nb))
    });

    for (name, stats) in graph_order {
        out.push('\n');
        out.push_str(DIVIDER);
        out.push('\n');

        let mut callers: Vec<(&SmallBytes, &osh_state::ZprofArcStats)> = zp
            .arcs
            .iter()
            .filter_map(|((caller, callee), arc)| (callee == name).then_some((caller, arc)))
            .collect();
        callers.sort_by(|(na, a), (nb, b)| {
            b.total_ns
                .cmp(&a.total_ns)
                .then_with(|| b.calls.cmp(&a.calls))
                .then_with(|| na.cmp(nb))
        });
        for (caller, arc) in callers {
            if let Some(&caller_num) = num_by_name.get(caller.as_bytes()) {
                write_arc_row(
                    &mut out,
                    arc,
                    stats.calls,
                    grand_total_ns,
                    caller,
                    caller_num,
                );
            }
        }

        let num = num_by_name.get(name.as_bytes()).copied().unwrap_or(0);
        write_summary_row(
            &mut out,
            num,
            name,
            stats.calls,
            stats.total_ns,
            stats.self_ns,
            grand_total_ns,
        );

        let mut callees: Vec<(&SmallBytes, &osh_state::ZprofArcStats)> = zp
            .arcs
            .iter()
            .filter_map(|((caller, callee), arc)| (caller == name).then_some((callee, arc)))
            .collect();
        callees.sort_by(|(na, a), (nb, b)| {
            b.total_ns
                .cmp(&a.total_ns)
                .then_with(|| b.calls.cmp(&a.calls))
                .then_with(|| na.cmp(nb))
        });
        for (callee, arc) in callees {
            if let (Some(&callee_num), Some(callee_stats)) =
                (num_by_name.get(callee.as_bytes()), zp.funcs.get(callee))
            {
                write_arc_row(
                    &mut out,
                    arc,
                    callee_stats.calls,
                    grand_total_ns,
                    callee,
                    callee_num,
                );
            }
        }
    }

    out
}
