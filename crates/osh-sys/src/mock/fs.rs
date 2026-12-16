//! Pure in-memory virtual filesystem used by [`crate::MockWorld`].

use std::collections::BTreeMap;

use osh_core::{NulFreeBytes, SmallBytes};

use crate::types::{DirEntry, FileMeta, OpenFlags, SysError};

#[derive(Clone, Debug)]
pub(super) enum MockNode {
    File { data: Vec<u8>, mode: u32 },
    Dir { mode: u32 },
    Symlink { target: Vec<u8>, mode: u32 },
}

#[derive(Clone, Debug)]
pub(super) struct MockFs {
    nodes: BTreeMap<Vec<u8>, MockNode>,
    cwd: Vec<u8>,
}

impl MockFs {
    pub(super) fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(b"/".to_vec(), MockNode::Dir { mode: 0o040755 });
        Self {
            nodes,
            cwd: b"/".to_vec(),
        }
    }

    pub(super) fn cwd(&self) -> &[u8] {
        &self.cwd
    }

    pub(super) fn len(&self) -> usize {
        self.nodes.len()
    }

    pub(super) fn add_dir(&mut self, path: &[u8]) {
        let norm = normalize_path(&self.cwd, path);
        self.ensure_parent_dirs(&norm);
        self.nodes.insert(norm, MockNode::Dir { mode: 0o040755 });
    }

    pub(super) fn add_file(&mut self, path: &[u8], content: Vec<u8>) {
        let norm = normalize_path(&self.cwd, path);
        self.ensure_parent_dirs(&norm);
        self.nodes.insert(
            norm,
            MockNode::File {
                data: content,
                mode: 0o100644,
            },
        );
    }

    pub(super) fn add_symlink(&mut self, path: &[u8], target: &[u8]) {
        let norm = normalize_path(&self.cwd, path);
        self.ensure_parent_dirs(&norm);
        self.nodes.insert(
            norm,
            MockNode::Symlink {
                target: target.to_vec(),
                mode: 0o120777,
            },
        );
    }

    pub(super) fn virtual_file(&self, path: &[u8]) -> Option<&[u8]> {
        let norm = normalize_path(&self.cwd, path);
        match self.nodes.get(&norm) {
            Some(MockNode::File { data, .. }) => Some(data.as_slice()),
            _ => None,
        }
    }

    pub(super) fn file_bytes(&self, resolved: &[u8]) -> Option<&[u8]> {
        match self.nodes.get(resolved) {
            Some(MockNode::File { data, .. }) => Some(data.as_slice()),
            _ => None,
        }
    }

    pub(super) fn file_bytes_mut(&mut self, resolved: &[u8]) -> Option<&mut Vec<u8>> {
        match self.nodes.get_mut(resolved) {
            Some(MockNode::File { data, .. }) => Some(data),
            _ => None,
        }
    }

    pub(super) fn prepare_open(
        &mut self,
        path: &NulFreeBytes,
        flags: OpenFlags,
        mode: u32,
        umask: u32,
    ) -> Result<Vec<u8>, SysError> {
        let resolved = self.resolve_path(path.as_bytes(), true)?;
        let writable = flags.write;

        match self.nodes.get_mut(&resolved) {
            Some(MockNode::Dir { .. }) => {
                if writable {
                    return Err(SysError::new(libc::EISDIR, "open"));
                }
            }
            Some(MockNode::File { data, .. }) => {
                if flags.create && flags.excl {
                    return Err(SysError::new(libc::EEXIST, "open"));
                }
                if flags.trunc && writable {
                    data.clear();
                }
            }
            Some(MockNode::Symlink { .. }) => {
                return Err(SysError::new(libc::ELOOP, "open"));
            }
            None => {
                if !flags.create {
                    return Err(SysError::new(libc::ENOENT, "open"));
                }
                let parent = parent_dir(&resolved);
                if !matches!(self.nodes.get(&parent), Some(MockNode::Dir { .. })) {
                    return Err(SysError::new(libc::ENOENT, "open"));
                }
                let effective_mode = 0o100000 | (mode & !umask & 0o777);
                self.nodes.insert(
                    resolved.clone(),
                    MockNode::File {
                        data: Vec::new(),
                        mode: effective_mode,
                    },
                );
            }
        }
        Ok(resolved)
    }

    pub(super) fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        let resolved = self.resolve_path(path.as_bytes(), true)?;
        match self.nodes.get(&resolved) {
            Some(MockNode::Dir { .. }) => {
                self.cwd = resolved;
                Ok(())
            }
            Some(_) => Err(SysError::new(libc::ENOTDIR, "chdir")),
            None => Err(SysError::new(libc::ENOENT, "chdir")),
        }
    }

    pub(super) fn stat(
        &self,
        path: &NulFreeBytes,
        follow_final: bool,
    ) -> Result<FileMeta, SysError> {
        let resolved = self.resolve_path(path.as_bytes(), follow_final)?;
        let label = if follow_final { "stat" } else { "lstat" };
        let node = self
            .nodes
            .get(&resolved)
            .ok_or_else(|| SysError::new(libc::ENOENT, label))?;
        Ok(node_to_meta(node))
    }

    pub(super) fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError> {
        let resolved = self.resolve_path(path.as_bytes(), true)?;
        match self.nodes.get(&resolved) {
            Some(MockNode::Dir { .. }) => {}
            Some(_) => return Err(SysError::new(libc::ENOTDIR, "opendir")),
            None => return Err(SysError::new(libc::ENOENT, "opendir")),
        }

        let mut prefix = resolved;
        if !prefix.ends_with(b"/") {
            prefix.push(b'/');
        }

        let mut entries = Vec::new();
        for (key, node) in &self.nodes {
            let Some(rest) = key.strip_prefix(prefix.as_slice()) else {
                continue;
            };
            if rest.is_empty() || rest.contains(&b'/') {
                continue;
            }
            entries.push(DirEntry {
                name: SmallBytes::from_slice(rest),
                is_dir: matches!(node, MockNode::Dir { .. }),
            });
        }
        Ok(entries)
    }

    fn ensure_parent_dirs(&mut self, norm_path: &[u8]) {
        let mut cur = Vec::new();
        for part in norm_path.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
            cur.push(b'/');
            cur.extend_from_slice(part);
            if cur.len() < norm_path.len() {
                self.nodes
                    .entry(cur.clone())
                    .or_insert(MockNode::Dir { mode: 0o040755 });
            }
        }
    }

    fn resolve_path(&self, path: &[u8], follow_final: bool) -> Result<Vec<u8>, SysError> {
        let mut current = normalize_path(&self.cwd, path);
        if !follow_final {
            return Ok(current);
        }
        for _ in 0..16 {
            match self.nodes.get(&current) {
                Some(MockNode::Symlink { target, .. }) => {
                    let base = parent_dir(&current);
                    current = normalize_path(&base, target);
                }
                _ => return Ok(current),
            }
        }
        Err(SysError::new(libc::ELOOP, "stat"))
    }
}

fn node_to_meta(node: &MockNode) -> FileMeta {
    match node {
        MockNode::File { data, mode } => FileMeta {
            size: data.len() as u64,
            mode: *mode,
            is_dir: false,
            is_file: true,
            is_symlink: false,
        },
        MockNode::Dir { mode } => FileMeta {
            size: 0,
            mode: *mode,
            is_dir: true,
            is_file: false,
            is_symlink: false,
        },
        MockNode::Symlink { target, mode } => FileMeta {
            size: target.len() as u64,
            mode: *mode,
            is_dir: false,
            is_file: false,
            is_symlink: true,
        },
    }
}

fn normalize_path(cwd: &[u8], raw: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    if !raw.starts_with(b"/") {
        for p in cwd.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
            parts.push(p);
        }
    }
    for p in raw.split(|&b| b == b'/') {
        match p {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return b"/".to_vec();
    }
    let mut out = Vec::new();
    for p in parts {
        out.push(b'/');
        out.extend_from_slice(p);
    }
    out
}

fn parent_dir(norm: &[u8]) -> Vec<u8> {
    match norm.iter().rposition(|&b| b == b'/') {
        Some(0) | None => b"/".to_vec(),
        Some(idx) => norm[..idx].to_vec(),
    }
}
