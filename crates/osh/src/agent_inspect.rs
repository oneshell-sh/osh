//! Static HIR inspection and policy preflight (`osh inspect`).

mod walk;

use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::DialectId;
use osh_parse::{DialectFrontend, SourceCursor, SyntaxView};
use osh_state::{ExecPolicy, ShellState};
use osh_vm::BuiltinDispatcher;

use self::walk::Inspector;
use crate::agent_json::JsonWriter;
use crate::dialect_dispatch::AnyFrontend;

/// Inspected simple or declaration command entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectCommand {
    pub head: Option<String>,
    pub argv: Vec<Option<String>>,
    pub assigns: Vec<String>,
    pub dynamic_head: bool,
    pub dynamic_args: bool,
    pub in_subshell: bool,
    pub in_cmd_subst: bool,
}

/// Inspected I/O redirection entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectRedir {
    pub fd: Option<i32>,
    pub op: &'static str,
    pub target: Option<String>,
    pub dynamic: bool,
}

/// Summary structural feature flags for a parsed shell script.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InspectFeatures {
    pub has_subshell: bool,
    pub has_cmd_subst: bool,
    pub has_proc_subst: bool,
    pub has_pipeline: bool,
    pub has_background: bool,
    pub has_eval_or_source: bool,
    pub has_dynamic_command: bool,
    pub has_write_redir: bool,
    pub has_network_access: bool,
}

/// Static policy evaluation result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InspectPolicyResult {
    pub allowed: bool,
    pub violations: Vec<String>,
}

/// Full report returned by [`inspect_source`] and serialized for `osh inspect`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectReport {
    pub dialect: String,
    pub ok: bool,
    pub commands: Vec<InspectCommand>,
    pub redirs: Vec<InspectRedir>,
    pub features: InspectFeatures,
    pub policy: InspectPolicyResult,
    pub error: Option<String>,
}

impl InspectReport {
    /// Serializes the report fields (without enclosing braces) into `w`.
    pub fn write_fields(&self, w: &mut JsonWriter) {
        w.raw("\"dialect\":");
        w.write_str(&self.dialect);
        w.raw(",\"commands\":[");
        for (i, cmd) in self.commands.iter().enumerate() {
            if i > 0 {
                w.raw(",");
            }
            w.raw("{\"head\":");
            w.write_opt_str(cmd.head.as_deref());
            w.raw(",\"argv\":[");
            for (j, arg) in cmd.argv.iter().enumerate() {
                if j > 0 {
                    w.raw(",");
                }
                w.write_opt_str(arg.as_deref());
            }
            w.raw("],\"assigns\":");
            w.write_str_array(&cmd.assigns);
            w.raw(",\"dynamic_head\":");
            w.write_bool(cmd.dynamic_head);
            w.raw(",\"dynamic_args\":");
            w.write_bool(cmd.dynamic_args);
            w.raw(",\"in_subshell\":");
            w.write_bool(cmd.in_subshell);
            w.raw(",\"in_cmd_subst\":");
            w.write_bool(cmd.in_cmd_subst);
            w.raw("}");
        }
        w.raw("],\"redirs\":[");
        for (i, r) in self.redirs.iter().enumerate() {
            if i > 0 {
                w.raw(",");
            }
            w.raw("{\"fd\":");
            match r.fd {
                Some(fd) => w.write_i64(i64::from(fd)),
                None => w.write_null(),
            }
            w.raw(",\"op\":");
            w.write_str(r.op);
            w.raw(",\"target\":");
            w.write_opt_str(r.target.as_deref());
            w.raw(",\"dynamic\":");
            w.write_bool(r.dynamic);
            w.raw("}");
        }
        w.raw("],\"features\":{\"has_subshell\":");
        w.write_bool(self.features.has_subshell);
        w.raw(",\"has_cmd_subst\":");
        w.write_bool(self.features.has_cmd_subst);
        w.raw(",\"has_proc_subst\":");
        w.write_bool(self.features.has_proc_subst);
        w.raw(",\"has_pipeline\":");
        w.write_bool(self.features.has_pipeline);
        w.raw(",\"has_background\":");
        w.write_bool(self.features.has_background);
        w.raw(",\"has_eval_or_source\":");
        w.write_bool(self.features.has_eval_or_source);
        w.raw(",\"has_dynamic_command\":");
        w.write_bool(self.features.has_dynamic_command);
        w.raw(",\"has_write_redir\":");
        w.write_bool(self.features.has_write_redir);
        w.raw(",\"has_network_access\":");
        w.write_bool(self.features.has_network_access);
        w.raw("},\"policy\":{\"allowed\":");
        w.write_bool(self.policy.allowed);
        w.raw(",\"violations\":");
        w.write_str_array(&self.policy.violations);
        w.raw("},\"error\":");
        w.write_opt_str(self.error.as_deref());
    }

    /// Serializes the standalone `osh.inspect.v1` JSON object.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut w = JsonWriter::new();
        w.raw("{\"schema\":\"osh.inspect.v1\",\"engine\":\"osh-rust\",\"ok\":");
        w.write_bool(self.ok);
        w.raw(",");
        self.write_fields(&mut w);
        w.raw("}");
        w.finish()
    }
}

/// Parses `source` under `dialect` without executing it and checks static `policy`.
#[must_use]
pub fn inspect_source(
    source: &[u8],
    dialect: DialectId,
    dialect_label: &str,
    policy: &ExecPolicy,
) -> InspectReport {
    let mut state = ShellState::new(dialect, false);
    let frontend = AnyFrontend::for_dialect(dialect);
    let mut cursor = SourceCursor::new(osh_core::SourceId(1), source);
    let mut walker = Inspector::default();
    let mut parse_error = None;

    loop {
        let syntax = state.syntax_view();
        let view = SyntaxView::with_options(&syntax);
        let parsed = {
            let interner = Arc::make_mut(&mut state.core.interner);
            frontend.parse_next_unit(&mut cursor, &view, interner)
        };
        match parsed {
            Ok(Some(unit)) => {
                walker.walk_stmt(&unit, &state.core.interner, unit.root, false, false);
            }
            Ok(None) => break,
            Err(diag) => {
                parse_error = Some(diag.message);
                break;
            }
        }
    }

    let violations = evaluate_static_policy(dialect, &walker, policy);
    let ok = parse_error.is_none();
    InspectReport {
        dialect: dialect_label.to_owned(),
        ok,
        commands: walker.commands,
        redirs: walker.redirs,
        features: walker.features,
        policy: InspectPolicyResult {
            allowed: violations.is_empty(),
            violations,
        },
        error: parse_error,
    }
}

pub(super) fn is_write_redir_op(op: &str) -> bool {
    matches!(
        op,
        "write" | "clobber" | "append" | "read_write" | "write_both" | "append_both"
    )
}

fn is_reserved_keyword(name: &str) -> bool {
    matches!(
        name,
        "if" | "then"
            | "elif"
            | "else"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "in"
            | "select"
            | "function"
            | "time"
            | "coproc"
            | "!"
            | "{"
            | "}"
            | "[["
            | "]]"
            | "repeat"
            | "foreach"
            | "end"
            | "nocorrect"
            | "noglob"
    )
}

fn push_unique(out: &mut Vec<String>, msg: String) {
    if !out.contains(&msg) {
        out.push(msg);
    }
}

fn evaluate_static_policy(
    dialect: DialectId,
    walker: &Inspector,
    policy: &ExecPolicy,
) -> Vec<String> {
    if !policy.is_active() {
        return Vec::new();
    }
    let builtins = BuiltinRegistry::new();
    let mut violations = Vec::new();

    if policy.no_write_redir {
        for r in &walker.redirs {
            if is_write_redir_op(r.op) {
                let target = r.target.as_deref().unwrap_or("<dynamic>");
                push_unique(
                    &mut violations,
                    format!("write redirection denied: {target}"),
                );
            }
        }
    } else if !policy.allow_write_dirs.is_empty() {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".to_owned());
        for r in &walker.redirs {
            if is_write_redir_op(r.op)
                && let Some(target) = r.target.as_deref()
                && let Some(reason) = policy.check_write_redir_resolved(&cwd, target)
            {
                push_unique(&mut violations, reason);
            }
        }
    }

    if policy.no_network {
        for r in &walker.redirs {
            if let Some(target) = r.target.as_deref()
                && ExecPolicy::is_network_path(target.as_bytes())
            {
                push_unique(&mut violations, format!("network access denied: {target}"));
            }
        }
        for cmd in &walker.commands {
            if let Some(head) = cmd.head.as_deref() {
                if matches!(head, "ztcp" | "zsocket" | "zftp") {
                    push_unique(&mut violations, format!("network access denied: {head}"));
                } else if head == "zmodload" {
                    for arg in cmd.argv[1..].iter().flatten() {
                        if ExecPolicy::is_network_module(arg.as_bytes()) {
                            push_unique(&mut violations, format!("network module denied: {arg}"));
                        }
                    }
                }
            }
        }
    }

    for cmd in &walker.commands {
        let Some(head) = cmd.head.as_deref() else {
            continue;
        };
        let is_shell_builtin = is_reserved_keyword(head)
            || <BuiltinRegistry as BuiltinDispatcher<osh_sys::MockWorld>>::is_builtin(
                &builtins,
                head.as_bytes(),
                dialect,
            )
            || <BuiltinRegistry as BuiltinDispatcher<osh_sys::MockWorld>>::is_special_builtin(
                &builtins,
                head.as_bytes(),
                dialect,
            )
            || walker.defined_funcs.contains(head);

        if !policy.deny_cmds.is_empty() {
            let deny_only = ExecPolicy {
                deny_cmds: policy.deny_cmds.clone(),
                ..ExecPolicy::default()
            };
            if let Err(reason) = deny_only.check_external(head.as_bytes()) {
                push_unique(&mut violations, reason);
                continue;
            }
        }

        if !is_shell_builtin && (policy.no_external || !policy.allow_cmds.is_empty()) {
            let ext_policy = ExecPolicy {
                no_external: policy.no_external,
                allow_cmds: policy.allow_cmds.clone(),
                ..ExecPolicy::default()
            };
            if let Err(reason) = ext_policy.check_external(head.as_bytes()) {
                push_unique(&mut violations, reason);
            }
        }
    }

    violations
}

#[cfg(test)]
mod tests {
    use osh_core::SmallBytes;

    use super::*;

    #[test]
    fn extracts_nested_commands_redirs_and_features() {
        let src = b"FOO=1 echo \"$(ls -la)\" > /tmp/out | cat <(echo hi) &";
        let report = inspect_source(src, DialectId::Bash, "bash", &ExecPolicy::default());
        assert!(report.ok);
        assert!(report.features.has_cmd_subst);
        assert!(report.features.has_proc_subst);
        assert!(report.features.has_pipeline);
        assert!(report.features.has_background);
        assert!(report.features.has_write_redir);
        assert!(
            report
                .commands
                .iter()
                .any(|c| c.head.as_deref() == Some("ls") && c.in_cmd_subst)
        );
        assert!(
            report
                .commands
                .iter()
                .any(|c| c.head.as_deref() == Some("echo") && c.in_subshell)
        );
        assert!(report.commands.iter().any(|c| c.assigns == vec!["FOO"]));
        assert!(
            report
                .redirs
                .iter()
                .any(|r| r.op == "write" && r.target.as_deref() == Some("/tmp/out"))
        );
    }

    #[test]
    fn static_policy_catches_write_network_deny_and_external() {
        let policy = ExecPolicy {
            no_external: true,
            no_write_redir: true,
            no_network: true,
            deny_cmds: vec![SmallBytes::from("rm")],
            allow_cmds: Vec::new(),
            allow_write_dirs: Vec::new(),
        };
        let src = b"fn() { :; }; fn; echo hi > /dev/tcp/127.0.0.1/80; rm foo; ls";
        let report = inspect_source(src, DialectId::Bash, "bash", &policy);
        assert!(report.ok);
        assert!(!report.policy.allowed);
        assert!(report.features.has_network_access);
        assert!(
            report
                .policy
                .violations
                .iter()
                .any(|v| v.contains("write redirection denied"))
        );
        assert!(
            report
                .policy
                .violations
                .iter()
                .any(|v| v.contains("network access denied"))
        );
        assert!(
            report
                .policy
                .violations
                .iter()
                .any(|v| v.contains("command denied: rm"))
        );
        assert!(
            report
                .policy
                .violations
                .iter()
                .any(|v| v.contains("external commands disabled: ls"))
        );
        assert!(!report.policy.violations.iter().any(|v| v.contains("fn")));
    }

    #[test]
    fn parse_error_returns_not_ok_with_json() {
        let report = inspect_source(
            b"if true; then",
            DialectId::Posix,
            "sh",
            &ExecPolicy::default(),
        );
        assert!(!report.ok);
        assert_eq!(report.dialect, "sh");
        assert!(report.error.is_some());
        let json = report.to_json();
        assert!(json.contains("\"schema\":\"osh.inspect.v1\""));
        assert!(json.contains("\"ok\":false"));
    }
}
