//! Safe installation of compatibility shell symlinks (`zsh`, `bash`, `rbash`, `sh`, `dash`).

use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::cli::CliError;
use crate::invocation::{resolve_shell_program_path, resolve_shims_dir};

/// Compatibility shim names installed by `osh --install-shims`.
pub const SHIM_NAMES: [&str; 5] = ["zsh", "bash", "rbash", "sh", "dash"];

const BLOCKED_SYSTEM_DIRS: [&str; 6] = [
    "/bin",
    "/usr/bin",
    "/sbin",
    "/usr/sbin",
    "/usr/local/bin",
    "/opt/homebrew/bin",
];

/// Resolves a prospective directory path to its canonical ancestor plus lexical suffix.
///
/// Relative paths are anchored to the current working directory. `.` components are skipped,
/// and `..` segments that escape above the deepest existing canonical ancestor are rejected.
///
/// # Errors
///
/// Returns an error message when the path is empty, hits a dangling symlink or non-directory
/// component, escapes above the canonical ancestor, or cannot be resolved.
pub fn canonicalize_prospective_dir(dir: &Path) -> Result<PathBuf, String> {
    if dir.as_os_str().is_empty() {
        return Err("empty directory path".to_owned());
    }
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("cannot determine current directory: {e}"))?
            .join(dir)
    };

    let mut tail: Vec<Component<'_>> = Vec::new();
    let mut cursor = abs.as_path();
    let base = loop {
        match std::fs::canonicalize(cursor) {
            Ok(canon) => break canon,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(cursor).is_ok() {
                    return Err(format!("dangling symlink in path: {}", cursor.display()));
                }
                let Some(parent) = cursor.parent() else {
                    return Err(format!("cannot resolve directory: {}", dir.display()));
                };
                let Some(last) = cursor.components().next_back() else {
                    return Err(format!("cannot resolve directory: {}", dir.display()));
                };
                if parent == cursor {
                    return Err(format!("cannot resolve directory: {}", dir.display()));
                }
                tail.push(last);
                cursor = parent;
            }
            Err(e) => {
                return Err(format!(
                    "cannot resolve directory {}: {e}",
                    cursor.display()
                ));
            }
        }
    };

    let mut result = base.clone();
    let mut depth = 0usize;
    for comp in tail.into_iter().rev() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return Err(format!(
                        "path escapes above existing ancestor {}: {}",
                        base.display(),
                        dir.display()
                    ));
                }
                result.pop();
                depth -= 1;
            }
            Component::Normal(seg) => {
                result.push(seg);
                depth += 1;
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    Ok(result)
}

fn is_blocked_dir(
    phys_dir: &Path,
    osh_logical_dir: Option<&Path>,
    osh_phys_dir: Option<&Path>,
) -> bool {
    for blocked in BLOCKED_SYSTEM_DIRS {
        let blocked_path = Path::new(blocked);
        if phys_dir == blocked_path {
            return true;
        }
        if let Ok(canon) = std::fs::canonicalize(blocked_path)
            && phys_dir == canon
        {
            return true;
        }
    }
    osh_logical_dir.is_some_and(|d| phys_dir == d) || osh_phys_dir.is_some_and(|d| phys_dir == d)
}

/// Atomically installs `zsh`, `bash`, `rbash`, `sh`, and `dash` symlinks pointing to `osh`.
///
/// Hard-blocks system bin directories and `osh`'s own directory (both logical and physical),
/// preflights every target before modifying the filesystem, and rolls back on any write error.
///
/// # Errors
///
/// Returns [`CliError`] with exit code 2 for blocked directories or conflicting target entries,
/// or exit code 1 for filesystem errors.
pub fn install_shims(raw_argv0: &[u8], explicit_dir: Option<&Path>) -> Result<PathBuf, CliError> {
    let current_exe = std::env::current_exe().map_err(|e| CliError {
        message: format!("cannot determine running executable: {e}"),
        exit_code: 1,
    })?;
    #[cfg(unix)]
    let expected_id = std::fs::metadata(&current_exe)
        .ok()
        .map(|m| crate::invocation::file_dev_ino(&m));

    let env_path = std::env::var_os("PATH").map(|p| p.into_encoded_bytes());
    let candidate_bytes = resolve_shell_program_path(raw_argv0, None, env_path.as_deref());
    let candidate = path_from_bytes(candidate_bytes.as_bytes());
    let osh_target = match candidate {
        Some(path)
            if path.is_absolute() && {
                #[cfg(unix)]
                {
                    expected_id.is_some_and(|exp| {
                        std::fs::metadata(path)
                            .is_ok_and(|m| crate::invocation::file_dev_ino(&m) == exp)
                    })
                }
                #[cfg(not(unix))]
                {
                    path.exists()
                }
            } =>
        {
            path.to_path_buf()
        }
        _ => std::fs::canonicalize(&current_exe).unwrap_or_else(|_| current_exe.clone()),
    };

    let osh_logical_dir = osh_target.parent();
    let osh_phys_dir = current_exe
        .parent()
        .and_then(|d| std::fs::canonicalize(d).ok());

    let raw_target = match explicit_dir {
        Some(dir) => dir.to_path_buf(),
        None => resolve_shims_dir(raw_argv0)?,
    };
    let prospective = canonicalize_prospective_dir(&raw_target).map_err(|message| CliError {
        message,
        exit_code: 2,
    })?;
    if is_blocked_dir(&prospective, osh_logical_dir, osh_phys_dir.as_deref()) {
        return Err(CliError {
            message: format!(
                "refusing to install shims into protected directory: {}",
                prospective.display()
            ),
            exit_code: 2,
        });
    }

    preflight_shims(
        &prospective,
        #[cfg(unix)]
        expected_id,
    )?;

    std::fs::create_dir_all(&prospective).map_err(|e| CliError {
        message: format!(
            "cannot create shims directory {}: {e}",
            prospective.display()
        ),
        exit_code: 1,
    })?;
    let phys_dir = std::fs::canonicalize(&prospective).map_err(|e| CliError {
        message: format!(
            "cannot canonicalize shims directory {}: {e}",
            prospective.display()
        ),
        exit_code: 1,
    })?;
    if is_blocked_dir(&phys_dir, osh_logical_dir, osh_phys_dir.as_deref()) {
        return Err(CliError {
            message: format!(
                "refusing to install shims into protected directory: {}",
                phys_dir.display()
            ),
            exit_code: 2,
        });
    }
    if phys_dir != prospective {
        preflight_shims(
            &phys_dir,
            #[cfg(unix)]
            expected_id,
        )?;
    }

    let pid = std::process::id();
    let mut applied: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(SHIM_NAMES.len());
    for name in SHIM_NAMES {
        let dest = phys_dir.join(name);
        let prev_target = match std::fs::symlink_metadata(&dest) {
            Ok(meta) if meta.file_type().is_symlink() => {
                Some(std::fs::read_link(&dest).map_err(|e| {
                    rollback(&applied, pid);
                    CliError {
                        message: format!("failed to read existing symlink {}: {e}", dest.display()),
                        exit_code: 1,
                    }
                })?)
            }
            Ok(_) => {
                rollback(&applied, pid);
                return Err(CliError {
                    message: format!("refusing to overwrite non-symlink path: {}", dest.display()),
                    exit_code: 2,
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                rollback(&applied, pid);
                return Err(CliError {
                    message: format!("failed to inspect {}: {e}", dest.display()),
                    exit_code: 1,
                });
            }
        };

        let tmp_path = phys_dir.join(format!(".{name}.osh-tmp.{pid}"));
        let _ = std::fs::remove_file(&tmp_path);
        if let Err(e) = create_symlink(&osh_target, &tmp_path) {
            let _ = std::fs::remove_file(&tmp_path);
            rollback(&applied, pid);
            return Err(CliError {
                message: format!("failed to stage symlink {}: {e}", tmp_path.display()),
                exit_code: 1,
            });
        }
        if let Err(e) = std::fs::rename(&tmp_path, &dest) {
            let _ = std::fs::remove_file(&tmp_path);
            rollback(&applied, pid);
            return Err(CliError {
                message: format!("failed to install shim {}: {e}", dest.display()),
                exit_code: 1,
            });
        }
        applied.push((dest, prev_target));
    }

    Ok(phys_dir)
}

fn preflight_shims(
    dir: &Path,
    #[cfg(unix)] expected_id: Option<(u64, u64)>,
) -> Result<(), CliError> {
    for name in SHIM_NAMES {
        let dest = dir.join(name);
        let meta = match std::fs::symlink_metadata(&dest) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(CliError {
                    message: format!("cannot inspect {}: {e}", dest.display()),
                    exit_code: 2,
                });
            }
        };
        if !meta.file_type().is_symlink() {
            return Err(CliError {
                message: format!(
                    "refusing to replace existing non-symlink: {}",
                    dest.display()
                ),
                exit_code: 2,
            });
        }
        #[cfg(unix)]
        let points_to_running = expected_id.is_some_and(|exp| {
            std::fs::metadata(&dest).is_ok_and(|m| crate::invocation::file_dev_ino(&m) == exp)
        });
        #[cfg(not(unix))]
        let points_to_running = false;

        let names_osh = std::fs::read_link(&dest)
            .ok()
            .is_some_and(|target| target.file_name() == Some(OsStr::new("osh")));

        if !points_to_running && !names_osh {
            return Err(CliError {
                message: format!("refusing to replace unrelated symlink: {}", dest.display()),
                exit_code: 2,
            });
        }
    }
    Ok(())
}

fn rollback(applied: &[(PathBuf, Option<PathBuf>)], pid: u32) {
    for (dest, prev_target) in applied.iter().rev() {
        match prev_target {
            Some(target) => {
                let name = dest.file_name().unwrap_or_default().to_string_lossy();
                if let Some(parent) = dest.parent() {
                    let tmp = parent.join(format!(".{name}.osh-rollback.{pid}"));
                    let _ = std::fs::remove_file(&tmp);
                    if create_symlink(target, &tmp).is_ok() {
                        let _ = std::fs::rename(&tmp, dest);
                    } else {
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            }
            None => {
                let _ = std::fs::remove_file(dest);
            }
        }
    }
}

fn create_symlink(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symlinks are not supported on this platform",
        ))
    }
}

fn path_from_bytes(bytes: &[u8]) -> Option<&Path> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(Path::new)
    }
}
