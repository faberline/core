//! Filesystem checks and modes for the paths inside a data root.
//!
//! The data root uses the typed checks. The public functions keep the
//! `anyhow` errors they have always returned, with the same text and the same
//! `io::Error` to downcast to, because services call them on their own paths.

use std::{fs, io, path::Path};

use super::error::{DataRootError, IoContext};

/// Refuse `path` if it is a symlink. A path that does not exist passes.
pub fn reject_symlink(path: &Path) -> anyhow::Result<()> {
    check_not_symlink(path).map_err(DataRootError::into_anyhow)
}

/// Set `path` to mode `0700` on unix. When the process does not own `path`, the
/// `chmod` fails; the call then succeeds only if `other` cannot write `path`
/// and the process can read it, and either `other` has no access or the group
/// can read, write and search it (the `fsGroup` case, mode `2775`). The mode of
/// such a root is not changed. Elsewhere this does nothing.
pub fn set_private_directory_mode(path: &Path) -> anyhow::Result<()> {
    private_directory_mode(path).map_err(DataRootError::into_anyhow)
}

/// Set `path` to mode `0600` on unix. Elsewhere this does nothing.
pub fn set_private_file_mode(path: &Path) -> anyhow::Result<()> {
    private_file_mode(path).map_err(DataRootError::into_anyhow)
}

pub(super) fn check_not_symlink(path: &Path) -> Result<(), DataRootError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(DataRootError::Symlink {
            path: path.to_path_buf(),
        }),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).io_context(|| format!("inspect {}", path.display())),
    }
}

pub(super) fn require_directory(path: &Path) -> Result<(), DataRootError> {
    let metadata = fs::symlink_metadata(path)
        .io_context(|| format!("inspect data directory {}", path.display()))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(DataRootError::NotADirectory {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

pub(super) fn require_regular_file(path: &Path) -> Result<(), DataRootError> {
    let metadata = fs::symlink_metadata(path)
        .io_context(|| format!("inspect data file {}", path.display()))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(DataRootError::NotARegularFile {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn private_directory_mode(path: &Path) -> Result<(), DataRootError> {
    private_root_mode(path).map(|_| ())
}

/// Like [`private_directory_mode`]. It returns `true` when `path` is a root
/// that the process does not own and that was left with its mode (the
/// `fsGroup` case). It returns `false` when the mode was set.
#[cfg(unix)]
pub(super) fn private_root_mode(path: &Path) -> Result<bool, DataRootError> {
    use std::os::unix::fs::PermissionsExt;
    private_directory_mode_with(path, |path| {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    })
}

#[cfg(not(unix))]
pub(super) fn private_root_mode(_path: &Path) -> Result<bool, DataRootError> {
    Ok(false)
}

/// Run `set_mode` on `path`. When it is refused with `PermissionDenied` (the
/// process does not own `path`, as with an `fsGroup` volume), the call still
/// succeeds if [`foreign_owned_root_is_usable`] accepts `path`; the mode is then
/// left as it is and the result is `Ok(true)`. Any other error is returned as it
/// is.
#[cfg(unix)]
fn private_directory_mode_with(
    path: &Path,
    set_mode: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<bool, DataRootError> {
    match set_mode(path) {
        Ok(()) => Ok(false),
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied
                && foreign_owned_root_is_usable(path) =>
        {
            Ok(true)
        }
        Err(error) => {
            Err(error).io_context(|| format!("set private directory mode on {}", path.display()))
        }
    }
}

/// True when the process can use `path` and `other` cannot write it. Either
/// `other` has no access and the process can read and search `path`, or the
/// process does not own `path` and its group can read, write and search it
/// (the `fsGroup` case, mode `2775`). The mode is never changed here.
#[cfg(unix)]
fn foreign_owned_root_is_usable(path: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    let mode = metadata.permissions().mode();
    if mode & 0o007 == 0 {
        return fs::read_dir(path).is_ok();
    }
    mode & 0o002 == 0
        && mode & 0o070 == 0o070
        && metadata.uid() != unsafe { libc::geteuid() }
        && process_can_rwx(path)
}

/// True when the process can read, write and search `path`. `access(2)`
/// checks with the real ids of the process.
#[cfg(unix)]
fn process_can_rwx(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::W_OK | libc::X_OK) == 0 }
}

#[cfg(not(unix))]
pub(super) fn private_directory_mode(_path: &Path) -> Result<(), DataRootError> {
    Ok(())
}

#[cfg(unix)]
pub(super) fn private_file_mode(path: &Path) -> Result<(), DataRootError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .io_context(|| format!("set private file mode on {}", path.display()))
}

#[cfg(not(unix))]
pub(super) fn private_file_mode(_path: &Path) -> Result<(), DataRootError> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
