//! Zero-allocation NDJSON line reader and direct-mapped static policy cache for `osh agent`.

use osh_core::{DialectId, Fd};
use osh_state::ExecPolicy;
use osh_sys::{FdIo, UnixWorld};

use crate::agent_inspect::inspect_source;
use crate::agent_json::find_byte_swar;

const READ_CHUNK: usize = 32_768;
const POLICY_CACHE_SLOTS: usize = 64;

/// Buffered NDJSON line reader yielding borrowed slices without per-line `Vec` allocations.
pub(super) struct ProtoLineReader {
    fd: Fd,
    buf: Vec<u8>,
    pos: usize,
}

impl ProtoLineReader {
    pub(super) fn new(fd: Fd) -> Self {
        Self {
            fd,
            buf: Vec::with_capacity(READ_CHUNK),
            pos: 0,
        }
    }

    fn read_until_newline(&mut self, world: &mut UnixWorld) -> Option<(usize, usize)> {
        loop {
            if let Some(rel) = find_byte_swar(&self.buf[self.pos..], b'\n') {
                let start = self.pos;
                let end = start + rel;
                self.pos = end + 1;
                return Some((start, end));
            }
            if self.pos > 0 {
                if self.pos >= self.buf.len() {
                    self.buf.clear();
                } else {
                    let rem = self.buf.len() - self.pos;
                    self.buf.copy_within(self.pos.., 0);
                    self.buf.truncate(rem);
                }
                self.pos = 0;
            }
            let old_len = self.buf.len();
            self.buf.resize(old_len + READ_CHUNK, 0);
            match world.read_fd(self.fd, &mut self.buf[old_len..]) {
                Ok(0) => {
                    self.buf.truncate(old_len);
                    if self.buf.is_empty() {
                        return None;
                    }
                    let end = self.buf.len();
                    self.pos = end;
                    return Some((0, end));
                }
                Ok(n) => {
                    self.buf.truncate(old_len + n);
                }
                Err(e) if e.is_interrupted() => {
                    self.buf.truncate(old_len);
                }
                Err(_) => {
                    self.buf.truncate(old_len);
                    return None;
                }
            }
        }
    }

    pub(super) fn read_line(&mut self, world: &mut UnixWorld) -> Option<&[u8]> {
        let (start, end) = self.read_until_newline(world)?;
        let mut slice = &self.buf[start..end];
        if slice.last() == Some(&b'\r') {
            slice = &slice[..slice.len() - 1];
        }
        Some(slice)
    }
}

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
    pub(super) fn new() -> Self {
        Self {
            entries: vec![None; POLICY_CACHE_SLOTS].into_boxed_slice(),
        }
    }

    pub(super) fn check(
        &mut self,
        cmd: &str,
        dialect: DialectId,
        dialect_label: &str,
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
        let report = inspect_source(bytes, dialect, dialect_label, static_policy);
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
pub(super) fn build_static_policy(policy: &ExecPolicy) -> Option<ExecPolicy> {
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
    use osh_sys::SeekWhence;

    #[test]
    fn proto_line_reader_handles_crlf_chunks_and_eof() {
        let mut world = UnixWorld::new();
        let fd = world.create_anon_capture_fd().expect("anon fd");
        let long_line = "x".repeat(READ_CHUNK + 128);
        let payload = format!("one\ntwo\r\n{long_line}\nlast");
        super::super::write_all_raw(&mut world, fd, payload.as_bytes()).expect("write");
        world.seek_fd(fd, 0, SeekWhence::Start).expect("seek");

        let mut reader = ProtoLineReader::new(fd);
        assert_eq!(reader.read_line(&mut world), Some(b"one".as_slice()));
        assert_eq!(reader.read_line(&mut world), Some(b"two".as_slice()));
        assert_eq!(reader.read_line(&mut world), Some(long_line.as_bytes()));
        assert_eq!(reader.read_line(&mut world), Some(b"last".as_slice()));
        assert_eq!(reader.read_line(&mut world), None);

        let _ = world.close_fd(fd);
    }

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
