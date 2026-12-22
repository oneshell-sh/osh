#![forbid(unsafe_code)]

//! Build script computing a deterministic 64-bit FNV-1a compile-time schema fingerprint
//! (`OSH_BYTECODE_SCHEMA_HASH`) over the archived IR, parser sources (when `../osh-parse/src` is
//! present in the workspace), and bytecode compiler/codec sources plus target ABI attributes.
//! `Cargo.lock` is fingerprinted separately in `crates/osh/build.rs`.

use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

const FIXED_SCHEMA_FILES: &[&str] = &[
    "../osh-core/src/bytes.rs",
    "../osh-core/src/ids.rs",
    "../osh-core/src/int_constant.rs",
    "../osh-core/src/policy.rs",
    "src/bytecode.rs",
];

const SCHEMA_DIRS: &[&str] = &["../osh-hir/src", "../osh-parse/src", "src/bytecode"];

const TARGET_ENV_KEYS: &[&str] = &[
    "TARGET",
    "CARGO_CFG_TARGET_ENDIAN",
    "CARGO_CFG_TARGET_POINTER_WIDTH",
];

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR environment variable unset")?,
    );

    println!("cargo:rerun-if-changed=build.rs");

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for &rel in FIXED_SCHEMA_FILES {
        let full = manifest_dir.join(rel);
        if full.is_file() {
            files.push((rel.to_owned(), full));
        }
    }

    let mut visited_dirs: Vec<String> = Vec::new();
    for &rel_dir in SCHEMA_DIRS {
        let full_dir = manifest_dir.join(rel_dir);
        if full_dir.is_dir() {
            collect_rs_files(&full_dir, rel_dir, &mut visited_dirs, &mut files)?;
        }
    }

    visited_dirs.sort();
    visited_dirs.dedup();
    for dir in &visited_dirs {
        println!("cargo:rerun-if-changed={dir}");
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);

    let mut hash = FNV_OFFSET_BASIS;
    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    hash = fnv1a_record(hash, b"pkg-version", pkg_ver.as_bytes());
    for &key in TARGET_ENV_KEYS {
        println!("cargo:rerun-if-env-changed={key}");
        let val = env::var(key).unwrap_or_default();
        hash = fnv1a_record(hash, key.as_bytes(), val.as_bytes());
    }

    for (rel_path, full_path) in &files {
        println!("cargo:rerun-if-changed={rel_path}");
        let bytes = fs::read(full_path)
            .map_err(|err| format!("failed to read schema file {rel_path}: {err}"))?;
        hash = fnv1a_record(hash, rel_path.as_bytes(), &bytes);
    }

    println!("cargo:rustc-env=OSH_BYTECODE_SCHEMA_HASH={hash:016x}");
    Ok(())
}

fn collect_rs_files(
    dir: &Path,
    rel_prefix: &str,
    visited_dirs: &mut Vec<String>,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), Box<dyn Error>> {
    visited_dirs.push(rel_prefix.to_owned());

    let mut entries: Vec<(String, PathBuf, fs::FileType)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            return Err(format!("non-UTF-8 path entry inside {rel_prefix}").into());
        };
        let file_type = entry.file_type()?;
        entries.push((name.to_owned(), entry.path(), file_type));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path, file_type) in entries {
        if file_type.is_dir() {
            if name == "tests" {
                continue;
            }
            let child_rel = format!("{rel_prefix}/{name}");
            collect_rs_files(&path, &child_rel, visited_dirs, out)?;
        } else if file_type.is_file() && is_schema_rs_file(&name) {
            out.push((format!("{rel_prefix}/{name}"), path));
        }
    }
    Ok(())
}

fn is_schema_rs_file(name: &str) -> bool {
    name.ends_with(".rs")
        && name != "tests.rs"
        && !name.starts_with("tests_")
        && !name.ends_with("_tests.rs")
}

fn fnv1a_record(mut hash: u64, key: &[u8], value: &[u8]) -> u64 {
    hash = fnv1a_update(hash, key);
    hash = fnv1a_update(hash, &[0]);
    hash = fnv1a_update(hash, &(value.len() as u64).to_le_bytes());
    hash = fnv1a_update(hash, value);
    fnv1a_update(hash, &[0xff])
}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}
