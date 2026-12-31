//! `.zwc` compiled dump validation, file-backed parse-error formatting, and `OsWorld` file I/O.

use std::sync::Arc;

use super::{MMAP_MIN_BYTES, MappedBundle};
use osh_core::{Fd, Interner, NulFreeBytes, SmallBytes, SourceId};
use osh_parse::diag::zsh_unclosed_message;
use osh_sys::{FileMeta, OpenFlags, OsWorld};
use osh_vm::bytecode::codec::{
    BytecodeCodecError, CachedEntry, VerifiedZwcHeader, aligned_bundle_with_capacity,
    decode_bytecode_bundle_lazy, verify_zwc_header_for_meta,
};
use osh_vm::{VmError, fast_hash64};

/// Outcome of metadata-only `.zwc` probing for streaming execution.
pub(crate) enum ZwcStreamProbe {
    /// Valid fresh `OSHB` `.zwc` ready for streaming execution.
    Ready {
        buf: Arc<dyn osh_hir::AlignedBytes>,
        header: VerifiedZwcHeader,
        zwc_path: SmallBytes,
    },
    /// No `.zwc` sibling exists, unreadable, or unrecognized non-zwc file.
    Absent,
    /// Existing `.zwc` is older than source or fails metadata freshness check.
    Stale,
    /// Valid foreign Zsh C `.zwc` dump or compatible-header incompatible-version `OSHB` bundle (silently fall back to source / `bytecode` cache).
    ForeignValid,
    /// Existing non-stale `.zwc` failed structural header or checksum validation.
    Corrupted {
        zwc_path: SmallBytes,
        name: SmallBytes,
    },
}

/// Outcome of probing a `<src_path>.zwc` sibling compiled by `zcompile`.
pub(crate) enum ZwcLoadResult {
    /// No `.zwc` sibling exists, unreadable, or unrecognized non-zwc file.
    Absent,
    /// Existing `.zwc` is older than source or fails source content freshness check.
    Stale,
    /// Valid foreign Zsh C `.zwc` dump (silently fall back to source / `bytecode` cache).
    ForeignValid,
    /// Valid fresh `OSHB` `.zwc` bytecode bundle (lazy function bodies deferred).
    Valid(Vec<CachedEntry>),
    /// Existing non-stale `.zwc` failed structural header or checksum validation.
    Corrupted {
        zwc_path: SmallBytes,
        name: SmallBytes,
    },
}

/// Validates a native Zsh C `.zwc` dump header (`FD_MAGIC` / `FD_OMAGIC` and `FDHead` bounds).
/// Returns `None` if `raw` does not carry a Zsh `.zwc` magic prefix.
fn validate_zsh_zwc_header(raw: &[u8]) -> Option<bool> {
    let magic = raw.get(0..4)?;
    let little = match magic {
        [0x07, 0x06, 0x05, 0x04] | [0x08, 0x07, 0x06, 0x05] => true,
        [0x04, 0x05, 0x06, 0x07] | [0x05, 0x06, 0x07, 0x08] => false,
        _ => return None,
    };
    if raw.len() < 64 {
        return Some(false);
    }
    let read_u32 = |off: usize| -> u32 {
        let bytes: [u8; 4] = raw[off..off + 4].try_into().unwrap_or([0; 4]);
        if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        }
    };
    // FD_PRELEN = 12 wordcodes (48 bytes), followed by FDHead { start, len, npats, strs }.
    // `start` is a wordcode offset (4 bytes/word), while `len` and `strs` are byte lengths.
    let start_bytes = u64::from(read_u32(48)).saturating_mul(4);
    let len = u64::from(read_u32(52));
    let npats = u64::from(read_u32(56));
    let strs = u64::from(read_u32(60));
    let total_bytes = raw.len() as u64;
    Some(
        start_bytes >= 64
            && start_bytes.saturating_add(len) <= total_bytes
            && strs <= len
            && npats <= len,
    )
}

fn is_benign_incompatible_oshb(raw: &[u8], err: &BytecodeCodecError) -> bool {
    match err {
        BytecodeCodecError::VersionMismatch { found, .. } => (1..=1024).contains(found),
        BytecodeCodecError::SchemaMismatch { .. } => {
            // OSHB v10 header is 80 bytes: checksum at 16..24 over 24..80+wire_len, wire_len at 72..80.
            if raw.len() < 80 {
                return false;
            }
            let wire_len_u64 = u64::from_le_bytes(raw[72..80].try_into().unwrap_or([0; 8]));
            let Ok(wire_len) = usize::try_from(wire_len_u64) else {
                return false;
            };
            let Some(wire_end) = 80usize
                .checked_add(wire_len)
                .filter(|&end| end <= raw.len())
            else {
                return false;
            };
            let expected_csum = u64::from_le_bytes(raw[16..24].try_into().unwrap_or([0; 8]));
            fast_hash64(&raw[24..wire_end]) == expected_csum
        }
        _ => false,
    }
}

/// Writes Zsh-compatible `<prefix><zwc_path>: invalid description: <name>\n` diagnostic to stderr.
pub(crate) fn write_zwc_corrupted_diag<W: OsWorld>(
    world: &mut W,
    diag_prefix: &[u8],
    zwc_path: &[u8],
    name: &[u8],
) {
    let mut line = Vec::with_capacity(diag_prefix.len() + zwc_path.len() + name.len() + 25);
    line.extend_from_slice(diag_prefix);
    line.extend_from_slice(zwc_path);
    line.extend_from_slice(b": invalid description: ");
    line.extend_from_slice(name);
    line.push(b'\n');
    write_stderr_all(world, &line);
}

/// Writes raw bytes to `Fd::STDERR` (best-effort, retrying on `EINTR`).
pub(crate) fn write_stderr_all<W: OsWorld>(world: &mut W, mut slice: &[u8]) {
    while !slice.is_empty() {
        match world.write_fd(Fd::STDERR, slice) {
            Ok(0) => break,
            Ok(n) => slice = &slice[n..],
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        }
    }
}

/// Formats a file-backed parse error in Zsh `<name>:<line>: <msg>` style.
#[must_use]
pub(crate) fn format_file_syntax_error(
    path: &[u8],
    source: &[u8],
    diag: &osh_parse::Diagnostic,
    wrapped: bool,
) -> String {
    let display_name = if wrapped {
        path.rsplit(|&b| b == b'/').next().unwrap_or(path)
    } else {
        path
    };
    let eof_msg = zsh_unclosed_message(diag);
    let raw_pos = if eof_msg.is_some() {
        diag.span.end
    } else {
        diag.span.start
    };
    let (body, raw_off) = if wrapped {
        let header_end = source.iter().position(|&b| b == b'\n').map_or(0, |p| p + 1);
        let after_hdr = &source[header_end..];
        let body = after_hdr.strip_suffix(b"}\n").unwrap_or(after_hdr);
        (body, (raw_pos as usize).saturating_sub(header_end))
    } else {
        (source, raw_pos as usize)
    };
    let clamped = raw_off.min(body.len());
    let line_no = 1 + body[..clamped].iter().filter(|&&b| b == b'\n').count();
    if let Some(msg) = eof_msg {
        return format!("{}:{line_no}: {msg}", String::from_utf8_lossy(display_name));
    }
    let near = if clamped >= body.len() || body[clamped] == b'\n' {
        "\\n".to_owned()
    } else {
        let tok_end = body[clamped..]
            .iter()
            .position(|&b| b.is_ascii_whitespace())
            .map_or(body.len(), |p| clamped + p)
            .min(clamped + 32);
        String::from_utf8_lossy(&body[clamped..tok_end]).into_owned()
    };
    format!(
        "{}:{line_no}: parse error near `{near}'",
        String::from_utf8_lossy(display_name)
    )
}

const MAX_ZWC_BYTES: u64 = 16 * 1024 * 1024;

/// Opens a trusted `.zwc` sibling and returns either a read-only `MAP_PRIVATE` mapping (for files
/// at or above [`MMAP_MIN_BYTES`]) or a private 16-byte-aligned heap snapshot.
///
/// # External-modification safety contract
///
/// `osh` itself always replaces `.zwc` bundles atomically via an `O_EXCL` temporary file followed
/// by `rename` (never truncating or overwriting an active inode in place). Under POSIX
/// `MAP_PRIVATE` semantics, concurrent external truncation or in-place overwrite by another
/// program outside `osh` could trigger `SIGBUS` or violate `rkyv`'s immutable-slice assumptions;
/// `.zwc` files are restricted to owner-owned, non-group/world-writable regular files.
fn open_trusted_zwc_backing<W: OsWorld>(
    world: &mut W,
    src_path: &[u8],
    src_meta: FileMeta,
) -> Result<(Arc<dyn osh_hir::AlignedBytes>, SmallBytes), ZwcLoadResult> {
    if src_path.is_empty() || src_path.ends_with(b".zwc") || src_path.contains(&0) {
        return Err(ZwcLoadResult::Absent);
    }
    let mut stack_buf = [0u8; 256];
    let nfb = if src_path.len() + 4 <= stack_buf.len() {
        stack_buf[..src_path.len()].copy_from_slice(src_path);
        stack_buf[src_path.len()..src_path.len() + 4].copy_from_slice(b".zwc");
        let Ok(n) = NulFreeBytes::new(&stack_buf[..src_path.len() + 4]) else {
            return Err(ZwcLoadResult::Absent);
        };
        n
    } else {
        let mut zwc = Vec::with_capacity(src_path.len() + 4);
        zwc.extend_from_slice(src_path);
        zwc.extend_from_slice(b".zwc");
        let Ok(n) = NulFreeBytes::new(zwc) else {
            return Err(ZwcLoadResult::Absent);
        };
        n
    };
    let euid = world.euid();
    let is_trusted = |m: FileMeta| {
        m.is_file && m.uid == euid && (m.mode & 0o022) == 0 && m.size <= MAX_ZWC_BYTES
    };
    let Ok(zwc_meta) = world.lstat(&nfb) else {
        return Err(ZwcLoadResult::Absent);
    };
    if zwc_meta.is_symlink || !is_trusted(zwc_meta) {
        return Err(ZwcLoadResult::Absent);
    }
    if (zwc_meta.mtime_sec, zwc_meta.mtime_nsec) < (src_meta.mtime_sec, src_meta.mtime_nsec) {
        return Err(ZwcLoadResult::Stale);
    }
    let Ok(fd) = world.open_fd(&nfb, OpenFlags::READ_ONLY_NONBLOCK, 0) else {
        return Err(ZwcLoadResult::Absent);
    };
    let Ok(fd_meta) = world.fstat_fd(fd) else {
        let _ = world.close_fd(fd);
        return Err(ZwcLoadResult::Absent);
    };
    if fd_meta.dev != zwc_meta.dev || fd_meta.ino != zwc_meta.ino || !is_trusted(fd_meta) {
        let _ = world.close_fd(fd);
        return Err(ZwcLoadResult::Absent);
    }
    let backing: Arc<dyn osh_hir::AlignedBytes> = if fd_meta.size >= MMAP_MIN_BYTES
        && let Ok(map_len) = usize::try_from(fd_meta.size)
        && let Some(mmap) = world.mmap_fd_readonly(fd, map_len)
    {
        let _ = world.close_fd(fd);
        Arc::new(MappedBundle(mmap))
    } else {
        let mut raw = aligned_bundle_with_capacity(fd_meta.size.min(4 * 1024 * 1024) as usize);
        let mut buf = [0u8; 32768];
        let mut ok = true;
        loop {
            match world.read_fd(fd, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if (raw.len() as u64).saturating_add(n as u64) > MAX_ZWC_BYTES {
                        ok = false;
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                Err(err) if err.is_interrupted() => continue,
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        let _ = world.close_fd(fd);
        if !ok {
            return Err(ZwcLoadResult::Absent);
        }
        Arc::new(raw)
    };
    Ok((backing, SmallBytes::from_slice(nfb.as_bytes())))
}

fn make_corrupted_zwc(zwc_path: SmallBytes, src_path: &[u8]) -> ZwcLoadResult {
    let base = src_path.rsplit(|&b| b == b'/').next().unwrap_or(src_path);
    ZwcLoadResult::Corrupted {
        zwc_path,
        name: SmallBytes::from_slice(base),
    }
}

/// Checks for a fresh `<src_path>.zwc` sibling compiled by `zcompile` and validates/decodes it.
pub(crate) fn try_load_zwc<W: OsWorld>(
    world: &mut W,
    src_path: &[u8],
    src_meta: FileMeta,
    source: &[u8],
    source_id: SourceId,
    interner: &mut Interner,
) -> ZwcLoadResult {
    let (backing, zwc_path) = match open_trusted_zwc_backing(world, src_path, src_meta) {
        Ok(pair) => pair,
        Err(res) => return res,
    };
    if backing.as_bytes().starts_with(b"OSHB") {
        let raw_keep = Arc::clone(&backing);
        let (stamp, entries) =
            match decode_bytecode_bundle_lazy(backing, None, source, source_id, interner) {
                Ok(decoded) => decoded,
                Err(ref err) if is_benign_incompatible_oshb(raw_keep.as_bytes(), err) => {
                    return ZwcLoadResult::Stale;
                }
                Err(_) => return make_corrupted_zwc(zwc_path, src_path),
            };
        if stamp.size != source.len() as u64 || stamp.content_hash != fast_hash64(source) {
            return ZwcLoadResult::Stale;
        }
        return ZwcLoadResult::Valid(entries);
    }
    if let Some(valid) = validate_zsh_zwc_header(backing.as_bytes()) {
        return if valid {
            ZwcLoadResult::ForeignValid
        } else {
            make_corrupted_zwc(zwc_path, src_path)
        };
    }
    ZwcLoadResult::Absent
}

/// Metadata-only `.zwc` probe that verifies header + `wire_checksum` for streaming execution.
pub(crate) fn probe_zwc_for_stream<W: OsWorld>(
    world: &mut W,
    src_path: &[u8],
    src_meta: FileMeta,
) -> ZwcStreamProbe {
    if !src_meta.is_file || (src_meta.dev == 0 && src_meta.ino == 0) {
        return ZwcStreamProbe::Stale;
    }
    let (backing, zwc_path) = match open_trusted_zwc_backing(world, src_path, src_meta) {
        Ok(pair) => pair,
        Err(ZwcLoadResult::Stale) => return ZwcStreamProbe::Stale,
        Err(_) => return ZwcStreamProbe::Absent,
    };
    if backing.as_bytes().starts_with(b"OSHB") {
        return match verify_zwc_header_for_meta(&backing, src_meta) {
            Ok(header) => ZwcStreamProbe::Ready {
                buf: backing,
                header,
                zwc_path,
            },
            Err(BytecodeCodecError::StampMismatch) => ZwcStreamProbe::Stale,
            Err(ref err) if is_benign_incompatible_oshb(backing.as_bytes(), err) => {
                ZwcStreamProbe::ForeignValid
            }
            Err(_) => {
                let base = src_path.rsplit(|&b| b == b'/').next().unwrap_or(src_path);
                ZwcStreamProbe::Corrupted {
                    zwc_path,
                    name: SmallBytes::from_slice(base),
                }
            }
        };
    }
    if let Some(valid) = validate_zsh_zwc_header(backing.as_bytes()) {
        return if valid {
            ZwcStreamProbe::ForeignValid
        } else {
            let base = src_path.rsplit(|&b| b == b'/').next().unwrap_or(src_path);
            ZwcStreamProbe::Corrupted {
                zwc_path,
                name: SmallBytes::from_slice(base),
            }
        };
    }
    ZwcStreamProbe::Absent
}

/// Probes `<src_path>.zwc`, emitting Zsh's `invalid description` warning if corrupted.
pub(crate) fn load_zwc_or_warn<W: OsWorld>(
    world: &mut W,
    diag_prefix: &[u8],
    src_path: &[u8],
    src_meta: FileMeta,
    source: &[u8],
    source_id: SourceId,
    interner: &mut Interner,
) -> Option<Vec<CachedEntry>> {
    match try_load_zwc(world, src_path, src_meta, source, source_id, interner) {
        ZwcLoadResult::Valid(entries) => Some(entries),
        ZwcLoadResult::Corrupted { zwc_path, name } => {
            write_zwc_corrupted_diag(world, diag_prefix, zwc_path.as_bytes(), name.as_bytes());
            None
        }
        ZwcLoadResult::Absent | ZwcLoadResult::Stale | ZwcLoadResult::ForeignValid => None,
    }
}

pub(crate) fn read_file_with_meta_via_world<W: OsWorld>(
    world: &mut W,
    path: &[u8],
) -> Result<(Vec<u8>, Option<FileMeta>), VmError> {
    let nfb = NulFreeBytes::new(path)
        .map_err(|_| VmError::Runtime("path contains interior NUL".to_owned()))?;
    let meta = world.stat(&nfb).ok();
    let fd = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0)?;
    let init_cap = meta
        .filter(|m| m.is_file)
        .map_or(0, |m| (m.size as usize).min(4 * 1024 * 1024));
    let mut out = Vec::with_capacity(init_cap);
    let mut buf = [0u8; 32768];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(e) => {
                let _ = world.close_fd(fd);
                return Err(VmError::Sys(e));
            }
        }
    }
    let _ = world.close_fd(fd);
    Ok((out, meta))
}

fn write_all_fd<W: OsWorld>(world: &mut W, fd: Fd, mut slice: &[u8]) -> Result<(), VmError> {
    while !slice.is_empty() {
        match world.write_fd(fd, slice) {
            Ok(0) => {
                let _ = world.close_fd(fd);
                return Err(VmError::Runtime("short write".to_owned()));
            }
            Ok(n) => slice = &slice[n..],
            Err(e) if e.is_interrupted() => continue,
            Err(e) => {
                let _ = world.close_fd(fd);
                return Err(VmError::Sys(e));
            }
        }
    }
    let _ = world.close_fd(fd);
    Ok(())
}

/// Atomically writes `data` to `path` via an exclusive temporary file and `rename` so readers with
/// active read-only `mmap` views never observe a truncated inode.
///
/// Never falls back to in-place `O_TRUNC` overwrites: if temp creation or `rename` fails, the
/// error is returned directly (and any created temp file is unlinked).
pub(crate) fn write_file_atomic_via_world<W: OsWorld>(
    world: &mut W,
    path: &[u8],
    data: &[u8],
) -> Result<(), VmError> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static TMP_SEQ: AtomicU32 = AtomicU32::new(0);
    let dst = NulFreeBytes::new(path)
        .map_err(|_| VmError::Runtime("path contains interior NUL".to_owned()))?;
    let pid = std::process::id();
    let excl = OpenFlags {
        read: false,
        write: true,
        create: true,
        trunc: false,
        append: false,
        excl: true,
        cloexec: true,
        nonblock: false,
    };
    for _ in 0..4 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut tmp_bytes = Vec::with_capacity(path.len() + 32);
        tmp_bytes.extend_from_slice(path);
        tmp_bytes.extend_from_slice(format!(".tmp.{pid}.{seq}").as_bytes());
        let tmp = NulFreeBytes::new(tmp_bytes)
            .map_err(|_| VmError::Runtime("path contains interior NUL".to_owned()))?;
        let fd = match world.open_fd(&tmp, excl, 0o644) {
            Ok(fd) => fd,
            Err(e) if e.is_already_exists() => continue,
            Err(e) => return Err(VmError::Sys(e)),
        };
        if let Err(err) = write_all_fd(world, fd, data) {
            let _ = world.unlink_path(&tmp);
            return Err(err);
        }
        if let Err(err) = world.rename_path(&tmp, &dst) {
            let _ = world.unlink_path(&tmp);
            return Err(VmError::Sys(err));
        }
        return Ok(());
    }
    Err(VmError::Runtime(
        "failed to allocate unique temporary file for atomic write".to_owned(),
    ))
}
