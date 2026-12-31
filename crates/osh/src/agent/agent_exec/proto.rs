//! Direct-mapped static policy cache for `osh mcp`.

use osh_core::DialectId;
use osh_state::ExecPolicy;

use crate::agent_inspect::inspect_source;

const POLICY_CACHE_SLOTS: usize = 64;

#[derive(Clone)]
struct StaticPolicyEntry {
    dialect: DialectId,
    hash: u64,
    cmd: Box<[u8]>,
    denied: Option<String>,
}

/// 64-slot direct-mapped cache for static `ExecPolicy` pre-flight checks.
pub(crate) struct StaticPolicyCache {
    entries: Box<[Option<StaticPolicyEntry>]>,
}

impl StaticPolicyCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: vec![None; POLICY_CACHE_SLOTS].into_boxed_slice(),
        }
    }

    pub(crate) fn check(
        &mut self,
        cmd: &str,
        dialect: DialectId,
        shell: &str,
        static_policy: &ExecPolicy,
    ) -> Option<String> {
        let bytes = cmd.as_bytes();
        let hash = fast_hash64(bytes);
        let idx = (hash as usize) & (POLICY_CACHE_SLOTS - 1);
        if let Some(ref entry) = self.entries[idx]
            && entry.dialect == dialect
            && entry.hash == hash
            && entry.cmd.as_ref() == bytes
        {
            return entry.denied.clone();
        }
        let report = inspect_source(bytes, dialect, shell, static_policy);
        let denied = if report.ok {
            report.policy.violations.into_iter().next()
        } else {
            None
        };
        self.entries[idx] = Some(StaticPolicyEntry {
            dialect,
            hash,
            cmd: bytes.into(),
            denied: denied.clone(),
        });
        denied
    }
}

/// Extracts the static-only subset of `policy` suitable for pre-flight AST checking.
pub(crate) fn build_static_policy(policy: &ExecPolicy) -> Option<ExecPolicy> {
    let sp = ExecPolicy {
        no_external: false,
        no_write_redir: policy.no_write_redir,
        no_network: policy.no_network,
        allow_cmds: Vec::new(),
        deny_cmds: policy.deny_cmds.clone(),
        allow_write_dirs: Vec::new(),
    };
    sp.is_active().then_some(sp)
}

#[inline]
fn fast_hash64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_policy_cache_covers_build_hits_misses_and_syntax_error() {
        let permissive = ExecPolicy::default();
        assert!(build_static_policy(&permissive).is_none());

        let policy = ExecPolicy {
            no_write_redir: true,
            deny_cmds: vec!["rm".into()],
            ..ExecPolicy::default()
        };
        let sp = build_static_policy(&policy).expect("static policy");
        let mut cache = StaticPolicyCache::new();

        assert!(
            cache
                .check("echo ok", DialectId::Bash, "bash", &sp)
                .is_none()
        );
        assert!(
            cache
                .check("echo ok", DialectId::Bash, "bash", &sp)
                .is_none()
        );

        let d1 = cache.check("rm -rf /tmp/x", DialectId::Bash, "bash", &sp);
        let d2 = cache.check("rm -rf /tmp/x", DialectId::Bash, "bash", &sp);
        assert!(d1.is_some() && d1 == d2);

        assert!(
            cache
                .check("if true; then echo", DialectId::Bash, "bash", &sp)
                .is_none()
        );
    }
}
