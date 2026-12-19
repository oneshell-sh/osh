#![forbid(unsafe_code)]

//! Build script computing a deterministic 64-bit FNV-1a compile-time schema fingerprint
//! (`OSH_BYTECODE_SCHEMA_HASH`) over the archived IR, parser, bytecode compiler/codec sources,
//! target ABI attributes, and the locked `rkyv` crate version.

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

const SCHEMA_DIRS: &[&str] = &[
    "../osh-hir/src",
    "../osh-parse-bash/src",
    "../osh-parse-zsh/src",
    "src/bytecode",
];

const TARGET_ENV_KEYS: &[&str] = &[
    "TARGET",
    "CARGO_CFG_TARGET_ENDIAN",
    "CARGO_CFG_TARGET_POINTER_WIDTH",
];

const CARGO_LOCK_REL: &str = "../../Cargo.lock";

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR environment variable unset")?,
    );

    println!("cargo:rerun-if-changed=build.rs");

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for &rel in FIXED_SCHEMA_FILES {
        let full = manifest_dir.join(rel);
        files.push((rel.to_owned(), full));
    }

    let mut visited_dirs: Vec<String> = Vec::new();
    for &rel_dir in SCHEMA_DIRS {
        collect_rs_files(
            &manifest_dir.join(rel_dir),
            rel_dir,
            &mut visited_dirs,
            &mut files,
        )?;
    }

    visited_dirs.sort();
    visited_dirs.dedup();
    for dir in &visited_dirs {
        println!("cargo:rerun-if-changed={dir}");
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);

    let mut hash = FNV_OFFSET_BASIS;
    for &key in TARGET_ENV_KEYS {
        println!("cargo:rerun-if-env-changed={key}");
        let val = env::var(key).unwrap_or_default();
        hash = fnv1a_record(hash, key.as_bytes(), val.as_bytes());
    }

    let lock_path = manifest_dir.join(CARGO_LOCK_REL);
    if lock_path.is_file() {
        println!("cargo:rerun-if-changed={CARGO_LOCK_REL}");
        if let Ok(lock_text) = fs::read_to_string(&lock_path) {
            for entry in extract_lock_pkg_versions(&lock_text, "rkyv") {
                hash = fnv1a_record(hash, b"cargo-lock:rkyv", entry.as_bytes());
            }
        }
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

fn extract_lock_pkg_versions(lock_text: &str, pkg_name: &str) -> Vec<String> {
    let target = format!("name = \"{pkg_name}\"");
    let mut found = Vec::new();
    let mut in_pkg = false;
    let mut matched = false;
    let mut version: Option<&str> = None;
    let mut checksum: Option<&str> = None;

    let flush =
        |found: &mut Vec<String>, matched: bool, version: Option<&str>, checksum: Option<&str>| {
            if matched && let Some(ver) = version {
                match checksum {
                    Some(sum) => found.push(format!("{ver}:{sum}")),
                    None => found.push(ver.to_owned()),
                }
            }
        };

    for raw_line in lock_text.lines() {
        let line = raw_line.trim();
        if line == "[[package]]" {
            flush(&mut found, matched, version, checksum);
            in_pkg = true;
            matched = false;
            version = None;
            checksum = None;
            continue;
        }
        if !in_pkg {
            continue;
        }
        if line == target {
            matched = true;
        } else if let Some(rest) = line.strip_prefix("version = \"")
            && let Some(ver) = rest.strip_suffix('"')
        {
            version = Some(ver);
        } else if let Some(rest) = line.strip_prefix("checksum = \"")
            && let Some(sum) = rest.strip_suffix('"')
        {
            checksum = Some(sum);
        }
    }
    flush(&mut found, matched, version, checksum);
    found.sort();
    found.dedup();
    found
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
