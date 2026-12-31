//! Pure-Rust lossless binary KV store and binding registry for `zsh/db/gdbm`.

use osh_core::{NulFreeBytes, SmallBytes};
use osh_sys::{OpenFlags, OsWorld, SysError, write_all_fd};
use rustc_hash::FxHashMap;

const MAGIC: &[u8; 8] = b"OSHDBM01";
const READ_BUF_SIZE: usize = 8192;

/// Active `ztie -d db/gdbm` binding linking a shell associative array to a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZgdbmBinding {
    pub param_name: SmallBytes,
    pub path: SmallBytes,
    pub read_only: bool,
    pub scope_depth: usize,
}

/// Per-session registry of tied `zsh/db/gdbm` parameters (preserves tie order).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZgdbmState {
    pub bindings: Vec<ZgdbmBinding>,
}

impl ZgdbmState {
    /// Registers or replaces a binding for `(param_name, scope_depth)`.
    pub fn insert(&mut self, binding: ZgdbmBinding) {
        if let Some(existing) = self
            .bindings
            .iter_mut()
            .find(|b| b.param_name == binding.param_name && b.scope_depth == binding.scope_depth)
        {
            *existing = binding;
        } else {
            self.bindings.push(binding);
        }
    }

    /// Finds the innermost active binding visible at or below `cur_depth`.
    #[must_use]
    pub fn find_active(&self, name: &[u8], cur_depth: usize) -> Option<&ZgdbmBinding> {
        self.bindings
            .iter()
            .rev()
            .filter(|b| b.param_name.as_bytes() == name && b.scope_depth <= cur_depth)
            .max_by_key(|b| b.scope_depth)
    }

    /// Removes and returns the innermost active binding for `name`.
    pub fn remove_active(&mut self, name: &[u8], cur_depth: usize) -> Option<ZgdbmBinding> {
        let best_idx = self
            .bindings
            .iter()
            .enumerate()
            .filter(|(_, b)| b.param_name.as_bytes() == name && b.scope_depth <= cur_depth)
            .max_by_key(|(_, b)| b.scope_depth)
            .map(|(idx, _)| idx)?;
        Some(self.bindings.remove(best_idx))
    }

    /// Drops any bindings tied strictly to `scope_depth` (used on function frame exit).
    pub fn drop_scope_depth(&mut self, scope_depth: usize) {
        self.bindings.retain(|b| b.scope_depth != scope_depth);
    }

    /// Returns parameter names in tie order for `$zgdbm_tied`.
    #[must_use]
    pub fn tied_names(&self) -> Vec<SmallBytes> {
        self.bindings.iter().map(|b| b.param_name.clone()).collect()
    }
}

/// Encodes arbitrary byte keys and values (including NULs and UTF-8) into `OSHDBM01` format.
#[must_use]
pub fn encode_kv_map(map: &FxHashMap<SmallBytes, SmallBytes>) -> Vec<u8> {
    let mut entries: Vec<(&[u8], &[u8])> = map
        .iter()
        .map(|(k, v)| (k.as_bytes(), v.as_bytes()))
        .collect();
    entries.sort_unstable_by_key(|(k, _)| *k);

    let mut out = Vec::with_capacity(12 + entries.len() * 16);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (k, v) in entries {
        out.extend_from_slice(&(k.len() as u32).to_le_bytes());
        out.extend_from_slice(k);
        out.extend_from_slice(&(v.len() as u32).to_le_bytes());
        out.extend_from_slice(v);
    }
    out
}

/// Decodes `OSHDBM01` bytes into a key-value map. Empty slices decode to an empty map.
pub fn decode_kv_map(bytes: &[u8]) -> Result<FxHashMap<SmallBytes, SmallBytes>, String> {
    if bytes.is_empty() {
        return Ok(FxHashMap::default());
    }
    if bytes.len() < 12 || &bytes[..8] != MAGIC {
        return Err("invalid db/gdbm file header".to_owned());
    }
    let count = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let mut pos = 12usize;
    let mut map = FxHashMap::default();
    for _ in 0..count {
        let klen = read_u32(bytes, &mut pos)? as usize;
        let k = read_slice(bytes, &mut pos, klen)?;
        let vlen = read_u32(bytes, &mut pos)? as usize;
        let v = read_slice(bytes, &mut pos, vlen)?;
        map.insert(SmallBytes::from_slice(k), SmallBytes::from_slice(v));
    }
    Ok(map)
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let end = pos
        .checked_add(4)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| "truncated db/gdbm file".to_owned())?;
    let val = u32::from_le_bytes([
        bytes[*pos],
        bytes[*pos + 1],
        bytes[*pos + 2],
        bytes[*pos + 3],
    ]);
    *pos = end;
    Ok(val)
}

fn read_slice<'a>(bytes: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], String> {
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| "truncated db/gdbm file".to_owned())?;
    let slice = &bytes[*pos..end];
    *pos = end;
    Ok(slice)
}

/// Loads all entries from an `OSHDBM01` file on `world` using a shared advisory lock.
pub fn load_db_file<W: OsWorld>(
    world: &mut W,
    path: &[u8],
) -> Result<FxHashMap<SmallBytes, SmallBytes>, String> {
    let nfb = NulFreeBytes::new(path.to_vec()).map_err(|_| "invalid db path".to_owned())?;
    let fd = world
        .open_fd(&nfb, OpenFlags::READ_ONLY, 0)
        .map_err(|e| format!("{}: {}", String::from_utf8_lossy(path), e.to_io_error()))?;
    let _ = world.flock_fd(fd, false);
    let mut data = Vec::new();
    let mut buf = [0u8; READ_BUF_SIZE];
    let read_res = loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => {}
            Err(e) => break Err(e),
        }
    };
    let _ = world.close_fd(fd);
    read_res
        .map_err(|e: SysError| format!("{}: {}", String::from_utf8_lossy(path), e.to_io_error()))?;
    decode_kv_map(&data)
}

/// Atomically truncates and writes all entries to an `OSHDBM01` file under an exclusive lock.
pub fn save_db_file<W: OsWorld>(
    world: &mut W,
    path: &[u8],
    map: &FxHashMap<SmallBytes, SmallBytes>,
) -> Result<(), String> {
    let nfb = NulFreeBytes::new(path.to_vec()).map_err(|_| "invalid db path".to_owned())?;
    let fd = world
        .open_fd(&nfb, OpenFlags::WRITE_CREATE, 0o666)
        .map_err(|e| format!("{}: {}", String::from_utf8_lossy(path), e.to_io_error()))?;
    let _ = world.flock_fd(fd, true);
    let encoded = encode_kv_map(map);
    let res = world
        .ftruncate_fd(fd, 0)
        .and_then(|()| write_all_fd(world, fd, &encoded));
    let _ = world.close_fd(fd);
    res.map_err(|e| format!("{}: {}", String::from_utf8_lossy(path), e.to_io_error()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_preserves_utf8_and_embedded_nuls() {
        let mut map = FxHashMap::default();
        map.insert(SmallBytes::from("漢字"), SmallBytes::from("値漢字"));
        map.insert(
            SmallBytes::from_slice(b"ab\0ef"),
            SmallBytes::from_slice(b"xy\0zw"),
        );
        let enc = encode_kv_map(&map);
        let dec = decode_kv_map(&enc).expect("decode");
        assert_eq!(dec, map);
    }

    #[test]
    fn empty_file_decodes_empty_and_bad_header_fails() {
        assert!(decode_kv_map(b"").expect("empty").is_empty());
        assert!(decode_kv_map(b"not-a-db-file").is_err());
    }
}
