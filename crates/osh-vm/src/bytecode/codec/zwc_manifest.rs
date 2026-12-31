//! Manifest reader for `zcompile -t` listing and member checks over `OSHB` `.zwc` bundles.

use osh_core::SmallBytes;
use rkyv::rancor::Error as RkyvError;
use rkyv::util::AlignedVec;

use super::{
    ArchivedWireBundle, BytecodeCodecError, HEADER_LEN, parse_and_verify_header,
    validate_body_blob_bounds,
};

/// Metadata emitted by `zcompile -t` for an `OSHB` `.zwc` bundle.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct ZwcManifest {
    /// Whether `-M` (mapped) was specified when compiling the bundle.
    pub mapped: bool,
    /// Original member names (file paths or function names) recorded at compile time.
    pub members: Vec<SmallBytes>,
}

/// Validates an `OSHB` `.zwc` bundle header, checksum, archive root, and bounds, returning its
/// recorded `zcompile -t` manifest.
///
/// # Errors
///
/// Returns [`BytecodeCodecError`] if the bundle is truncated, has invalid magic/version/schema
/// hash, fails checksum, has an invalid `rkyv` archive root, or fails trailing-bound checks.
pub fn read_zwc_manifest(bytes: &[u8]) -> Result<ZwcManifest, BytecodeCodecError> {
    let hdr = parse_and_verify_header(bytes, None)?;
    let payload = &bytes[HEADER_LEN..hdr.wire_end];
    let mut aligned = AlignedVec::<16>::with_capacity(payload.len());
    aligned.extend_from_slice(payload);
    let archived = rkyv::access::<ArchivedWireBundle, RkyvError>(&aligned)
        .map_err(|_| BytecodeCodecError::InvalidArchive)?;
    let _ = validate_body_blob_bounds(bytes, hdr.wire_end, archived)?;
    let members = archived
        .zwc_members
        .iter()
        .map(|m| SmallBytes::from_slice(m.as_slice()))
        .collect();
    Ok(ZwcManifest {
        mapped: archived.zwc_mapped,
        members,
    })
}
