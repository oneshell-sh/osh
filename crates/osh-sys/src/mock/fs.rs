//! Pure in-memory virtual filesystem used by [`crate::MockWorld`].

use std::collections::BTreeMap;

use osh_core::{NulFreeBytes, SmallBytes};

use crate::types::{DirEntry, FileMeta, OpenFlags, SysError};

const DEFAULT_DEV: u64 = 1;

#[derive(Copy, Clone, Debug)]
pub(super) struct MockMeta {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub uid: u32,
    pub gid: u32,
    pub atime_sec: i64,
    pub atime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
}

#[derive(Clone, Debug)]
pub(super) enum MockNode {
    File { data: Vec<u8>, mode: u32 },
    Dir { mode: u32 },
    Symlink { target: Vec<u8>, mode: u32 },
}

#[derive(Clone, Debug)]
struct MockEntry {
    node: MockNode,
    meta: MockMeta,
}

#[derive(Clone, Debug)]
pub(super) struct MockFs {
    nodes: BTreeMap<Vec<u8>, MockEntry>,
    xattrs: BTreeMap<(Vec<u8>, Vec<u8>), Vec<u8>>,
    cwd: Vec<u8>,
    next_ino: u64,
}

impl MockFs {
    pub(super) fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            b"/".to_vec(),
            MockEntry {
                node: MockNode::Dir { mode: 0o040755 },
                meta: MockMeta {
                    dev: DEFAULT_DEV,
                    ino: 1,
                    nlink: 2,
                    uid: 0,
                    gid: 0,
                    atime_sec: 0,
                    atime_nsec: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    ctime_sec: 0,
                },
            },
        );
        Self {
            nodes,
            xattrs: BTreeMap::new(),
            cwd: b"/".to_vec(),
            next_ino: 2,
        }
    }

    pub(super) fn cwd(&self) -> &[u8] {
        &self.cwd
    }

    pub(super) fn len(&self) -> usize {
        self.nodes.len()
    }

    fn alloc_meta(&mut self, nlink: u64, uid: u32, gid: u32, now: (i64, u32)) -> MockMeta {
        let ino = self.next_ino;
        self.next_ino += 1;
        MockMeta {
            dev: DEFAULT_DEV,
            ino,
            nlink,
            uid,
            gid,
            atime_sec: now.0,
            atime_nsec: i64::from(now.1),
            mtime_sec: now.0,
            mtime_nsec: i64::from(now.1),
            ctime_sec: now.0,
        }
    }

    pub(super) fn add_dir(&mut self, path: &[u8], uid: u32, gid: u32, now: (i64, u32)) {
        let norm = normalize_path(&self.cwd, path);
        self.ensure_parent_dirs(&norm, uid, gid, now);
        let meta = self.alloc_meta(2, uid, gid, now);
        self.nodes.insert(
            norm,
            MockEntry {
                node: MockNode::Dir { mode: 0o040755 },
                meta,
            },
        );
    }

    pub(super) fn add_file(
        &mut self,
        path: &[u8],
        content: Vec<u8>,
        uid: u32,
        gid: u32,
        now: (i64, u32),
    ) {
        let norm = normalize_path(&self.cwd, path);
        self.ensure_parent_dirs(&norm, uid, gid, now);
        let meta = self.alloc_meta(1, uid, gid, now);
        self.nodes.insert(
            norm,
            MockEntry {
                node: MockNode::File {
                    data: content,
                    mode: 0o100644,
                },
                meta,
            },
        );
    }

    pub(super) fn add_symlink(
        &mut self,
        path: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
        now: (i64, u32),
    ) {
        let norm = normalize_path(&self.cwd, path);
        self.ensure_parent_dirs(&norm, uid, gid, now);
        let meta = self.alloc_meta(1, uid, gid, now);
        self.nodes.insert(
            norm,
            MockEntry {
                node: MockNode::Symlink {
                    target: target.to_vec(),
                    mode: 0o120777,
                },
                meta,
            },
        );
    }

    pub(super) fn set_mtime(&mut self, path: &[u8], mtime_sec: i64, mtime_nsec: i64) -> bool {
        let norm = normalize_path(&self.cwd, path);
        let Some(entry) = self.nodes.get_mut(&norm) else {
            return false;
        };
        entry.meta.mtime_sec = mtime_sec;
        entry.meta.mtime_nsec = mtime_nsec;
        true
    }

    pub(super) fn set_dev_ino(&mut self, path: &[u8], dev: u64, ino: u64) -> bool {
        let norm = normalize_path(&self.cwd, path);
        let Some(entry) = self.nodes.get_mut(&norm) else {
            return false;
        };
        entry.meta.dev = dev;
        entry.meta.ino = ino;
        true
    }

    pub(super) fn set_owner(&mut self, path: &[u8], uid: u32, gid: u32) -> bool {
        let norm = normalize_path(&self.cwd, path);
        let Some(entry) = self.nodes.get_mut(&norm) else {
            return false;
        };
        entry.meta.uid = uid;
        entry.meta.gid = gid;
        true
    }

    pub(super) fn set_nlink(&mut self, path: &[u8], nlink: u64) -> bool {
        let norm = normalize_path(&self.cwd, path);
        let Some(entry) = self.nodes.get_mut(&norm) else {
            return false;
        };
        entry.meta.nlink = nlink;
        true
    }

    pub(super) fn virtual_file(&self, path: &[u8]) -> Option<&[u8]> {
        let norm = normalize_path(&self.cwd, path);
        match self.nodes.get(&norm).map(|e| &e.node) {
            Some(MockNode::File { data, .. }) => Some(data.as_slice()),
            _ => None,
        }
    }

    pub(super) fn file_bytes(&self, resolved: &[u8]) -> Option<&[u8]> {
        match self.nodes.get(resolved).map(|e| &e.node) {
            Some(MockNode::File { data, .. }) => Some(data.as_slice()),
            _ => None,
        }
    }

    pub(super) fn file_bytes_mut(&mut self, resolved: &[u8]) -> Option<&mut Vec<u8>> {
        match self.nodes.get_mut(resolved).map(|e| &mut e.node) {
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
        owner: (u32, u32),
        now: (i64, u32),
    ) -> Result<Vec<u8>, SysError> {
        let resolved = self.resolve_path(path.as_bytes(), true)?;
        let writable = flags.write;

        match self.nodes.get_mut(&resolved).map(|e| &mut e.node) {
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
                if !matches!(
                    self.nodes.get(&parent).map(|e| &e.node),
                    Some(MockNode::Dir { .. })
                ) {
                    return Err(SysError::new(libc::ENOENT, "open"));
                }
                let effective_mode = 0o100000 | (mode & !umask & 0o777);
                let meta = self.alloc_meta(1, owner.0, owner.1, now);
                self.nodes.insert(
                    resolved.clone(),
                    MockEntry {
                        node: MockNode::File {
                            data: Vec::new(),
                            mode: effective_mode,
                        },
                        meta,
                    },
                );
            }
        }
        Ok(resolved)
    }

    pub(super) fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        let resolved = self.resolve_path(path.as_bytes(), true)?;
        match self.nodes.get(&resolved).map(|e| &e.node) {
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
        let entry = self
            .nodes
            .get(&resolved)
            .ok_or_else(|| SysError::new(libc::ENOENT, label))?;
        Ok(entry_to_meta(entry))
    }

    pub(super) fn stat_resolved(&self, resolved: &[u8]) -> Result<FileMeta, SysError> {
        let entry = self
            .nodes
            .get(resolved)
            .ok_or_else(|| SysError::new(libc::EBADF, "fstat"))?;
        Ok(entry_to_meta(entry))
    }

    pub(super) fn get_xattr(
        &self,
        path: &NulFreeBytes,
        name: &NulFreeBytes,
        follow_symlinks: bool,
    ) -> Result<Vec<u8>, SysError> {
        let resolved = self.resolve_path(path.as_bytes(), follow_symlinks)?;
        if !self.nodes.contains_key(&resolved) {
            return Err(SysError::new(libc::ENOENT, "getxattr"));
        }
        self.xattrs
            .get(&(resolved, name.as_bytes().to_vec()))
            .cloned()
            .ok_or_else(|| SysError::new(libc::ENODATA, "getxattr"))
    }

    pub(super) fn set_xattr(
        &mut self,
        path: &NulFreeBytes,
        name: &NulFreeBytes,
        value: &[u8],
        follow_symlinks: bool,
    ) -> Result<(), SysError> {
        let resolved = self.resolve_path(path.as_bytes(), follow_symlinks)?;
        if !self.nodes.contains_key(&resolved) {
            return Err(SysError::new(libc::ENOENT, "setxattr"));
        }
        self.xattrs
            .insert((resolved, name.as_bytes().to_vec()), value.to_vec());
        Ok(())
    }

    pub(super) fn remove_xattr(
        &mut self,
        path: &NulFreeBytes,
        name: &NulFreeBytes,
        follow_symlinks: bool,
    ) -> Result<(), SysError> {
        let resolved = self.resolve_path(path.as_bytes(), follow_symlinks)?;
        if !self.nodes.contains_key(&resolved) {
            return Err(SysError::new(libc::ENOENT, "removexattr"));
        }
        if self
            .xattrs
            .remove(&(resolved, name.as_bytes().to_vec()))
            .is_none()
        {
            return Err(SysError::new(libc::ENODATA, "removexattr"));
        }
        Ok(())
    }

    pub(super) fn list_xattr(
        &self,
        path: &NulFreeBytes,
        follow_symlinks: bool,
    ) -> Result<Vec<SmallBytes>, SysError> {
        let resolved = self.resolve_path(path.as_bytes(), follow_symlinks)?;
        if !self.nodes.contains_key(&resolved) {
            return Err(SysError::new(libc::ENOENT, "listxattr"));
        }
        let mut names = Vec::new();
        for (p, attr) in self.xattrs.keys() {
            if p == &resolved {
                names.push(SmallBytes::from_slice(attr));
            }
        }
        Ok(names)
    }

    pub(super) fn rename_path(
        &mut self,
        from_norm: &[u8],
        to_norm: &[u8],
        to_is_unlinked: bool,
    ) -> Result<(), SysError> {
        let Some(src) = self.nodes.get(from_norm) else {
            return Err(SysError::new(libc::ENOENT, "rename"));
        };
        let src_is_dir = matches!(src.node, MockNode::Dir { .. });
        let dst_parent = parent_dir(to_norm);
        if !matches!(
            self.nodes.get(&dst_parent).map(|e| &e.node),
            Some(MockNode::Dir { .. })
        ) {
            return Err(SysError::new(libc::ENOENT, "rename"));
        }
        if from_norm == to_norm {
            return Ok(());
        }
        if !to_is_unlinked && let Some(dst) = self.nodes.get(to_norm) {
            let dst_is_dir = matches!(dst.node, MockNode::Dir { .. });
            if src_is_dir && !dst_is_dir {
                return Err(SysError::new(libc::ENOTDIR, "rename"));
            }
            if !src_is_dir && dst_is_dir {
                return Err(SysError::new(libc::EISDIR, "rename"));
            }
        }
        let Some(entry) = self.nodes.remove(from_norm) else {
            return Err(SysError::new(libc::ENOENT, "rename"));
        };
        self.nodes.insert(to_norm.to_vec(), entry);
        if src_is_dir {
            let mut from_prefix = from_norm.to_vec();
            if !from_prefix.ends_with(b"/") {
                from_prefix.push(b'/');
            }
            let descendants: Vec<Vec<u8>> = self
                .nodes
                .keys()
                .filter(|k| k.starts_with(&from_prefix))
                .cloned()
                .collect();
            for old_key in descendants {
                if let Some(child) = self.nodes.remove(&old_key) {
                    let rest = &old_key[from_prefix.len()..];
                    let mut new_key = Vec::with_capacity(to_norm.len() + 1 + rest.len());
                    new_key.extend_from_slice(to_norm);
                    if !new_key.ends_with(b"/") {
                        new_key.push(b'/');
                    }
                    new_key.extend_from_slice(rest);
                    self.nodes.insert(new_key, child);
                }
            }
        }
        self.xattrs.retain(|(p, _), _| p.as_slice() != to_norm);
        let moved_xattrs: Vec<(Vec<u8>, Vec<u8>)> = self
            .xattrs
            .keys()
            .filter(|(p, _)| p.as_slice() == from_norm)
            .cloned()
            .collect();
        for key in moved_xattrs {
            if let Some(val) = self.xattrs.remove(&key) {
                self.xattrs.insert((to_norm.to_vec(), key.1), val);
            }
        }
        Ok(())
    }

    pub(super) fn truncate_resolved(&mut self, resolved: &[u8], len: u64) -> Result<(), SysError> {
        let target = usize::try_from(len).map_err(|_| SysError::new(libc::EINVAL, "ftruncate"))?;
        let Some(data) = self.file_bytes_mut(resolved) else {
            return Err(SysError::new(libc::EINVAL, "ftruncate"));
        };
        data.resize(target, 0);
        Ok(())
    }

    pub(super) fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError> {
        let resolved = self.resolve_path(path.as_bytes(), true)?;
        match self.nodes.get(&resolved).map(|e| &e.node) {
            Some(MockNode::Dir { .. }) => {}
            Some(_) => return Err(SysError::new(libc::ENOTDIR, "opendir")),
            None => return Err(SysError::new(libc::ENOENT, "opendir")),
        }

        let mut prefix = resolved;
        if !prefix.ends_with(b"/") {
            prefix.push(b'/');
        }

        let mut entries = Vec::new();
        for (key, entry) in &self.nodes {
            let Some(rest) = key.strip_prefix(prefix.as_slice()) else {
                continue;
            };
            if rest.is_empty() || rest.contains(&b'/') {
                continue;
            }
            let (kind, is_dir) = match entry.node {
                MockNode::Dir { .. } => (crate::DirEntryKind::Dir, true),
                MockNode::File { .. } => (crate::DirEntryKind::File, false),
                MockNode::Symlink { .. } => (crate::DirEntryKind::Symlink, false),
            };
            entries.push(DirEntry {
                name: SmallBytes::from_slice(rest),
                is_dir,
                kind,
            });
        }
        Ok(entries)
    }

    fn ensure_parent_dirs(&mut self, norm_path: &[u8], uid: u32, gid: u32, now: (i64, u32)) {
        let mut cur = Vec::new();
        for part in norm_path.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
            cur.push(b'/');
            cur.extend_from_slice(part);
            if cur.len() < norm_path.len() && !self.nodes.contains_key(&cur) {
                let meta = self.alloc_meta(2, uid, gid, now);
                self.nodes.insert(
                    cur.clone(),
                    MockEntry {
                        node: MockNode::Dir { mode: 0o040755 },
                        meta,
                    },
                );
            }
        }
    }

    fn resolve_path(&self, path: &[u8], follow_final: bool) -> Result<Vec<u8>, SysError> {
        let mut current = normalize_path(&self.cwd, path);
        if !follow_final {
            return Ok(current);
        }
        for _ in 0..16 {
            match self.nodes.get(&current).map(|e| &e.node) {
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

fn entry_to_meta(entry: &MockEntry) -> FileMeta {
    let m = entry.meta;
    let (size, mode, is_dir, is_file, is_symlink) = match &entry.node {
        MockNode::File { data, mode } => (data.len() as u64, *mode, false, true, false),
        MockNode::Dir { mode } => (0, *mode, true, false, false),
        MockNode::Symlink { target, mode } => (target.len() as u64, *mode, false, false, true),
    };
    FileMeta {
        size,
        mode,
        is_dir,
        is_file,
        is_symlink,
        dev: m.dev,
        ino: m.ino,
        nlink: m.nlink,
        uid: m.uid,
        gid: m.gid,
        atime_sec: m.atime_sec,
        atime_nsec: m.atime_nsec,
        mtime_sec: m.mtime_sec,
        mtime_nsec: m.mtime_nsec,
        ctime_sec: m.ctime_sec,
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
