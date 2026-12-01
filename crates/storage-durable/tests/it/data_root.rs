use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use storage_durable::{DataRoot, DataRootError, DataRootPolicy};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    role: String,
}

#[derive(Clone)]
struct Policy;

impl DataRootPolicy for Policy {
    type Manifest = Manifest;

    fn product_name(&self) -> &'static str {
        "fixture"
    }

    fn directories(&self) -> &'static [&'static str] {
        &["wal/logs", "segments/logs", "tmp"]
    }

    fn legacy_markers(&self) -> &'static [&'static str] {
        &["legacy.data"]
    }

    fn create_manifest(&self, _root: &Path) -> Result<Self::Manifest, DataRootError> {
        Ok(Manifest {
            version: 1,
            role: "store".into(),
        })
    }

    fn validate_manifest(&self, manifest: &Self::Manifest) -> Result<(), DataRootError> {
        if manifest.version != 1 {
            return Err(DataRootError::other("unsupported fixture format"));
        }
        Ok(())
    }

    fn legacy_error(&self, marker: &Path) -> DataRootError {
        DataRootError::other(format!("legacy fixture data at {}", marker.display()))
    }
}

#[test]
fn root_is_private_versioned_and_exclusively_locked() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("data");
    let root = DataRoot::open(&path, Policy).unwrap();
    assert_eq!(root.manifest().version, 1);
    for relative in ["wal/logs", "segments/logs", "tmp"] {
        assert!(path.join(relative).is_dir());
    }
    let error = DataRoot::open(&path, Policy)
        .err()
        .expect("second owner must be refused");
    assert!(error.to_string().contains("another fixture process"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(path.join("layout.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn legacy_and_symlink_roots_fail_without_overwrite() {
    let legacy = tempfile::tempdir().unwrap();
    let marker = legacy.path().join("legacy.data");
    std::fs::write(&marker, b"keep-me").unwrap();
    let error = DataRoot::open(legacy.path(), Policy)
        .err()
        .expect("legacy root must fail");
    assert!(error.to_string().contains("legacy fixture data"));
    assert_eq!(std::fs::read(marker).unwrap(), b"keep-me");
    assert!(!legacy.path().join("layout.json").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link: PathBuf = parent.path().join("link");
        symlink(&target, &link).unwrap();
        assert!(DataRoot::open(link, Policy).is_err());
    }
}

#[cfg(unix)]
#[test]
fn owner_still_sets_0700_on_a_group_writable_root() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("data");
    std::fs::create_dir(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o770)).unwrap();
    let _root = DataRoot::open(&path, Policy).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn service_can_update_its_manifest_through_the_shared_atomic_path() {
    let temp = tempfile::tempdir().unwrap();
    let mut root = DataRoot::open(temp.path(), Policy).unwrap();
    root.replace_manifest(Manifest {
        version: 1,
        role: "restored".into(),
    })
    .unwrap();
    drop(root);

    let reopened = DataRoot::open(temp.path(), Policy).unwrap();
    assert_eq!(reopened.manifest().role, "restored");
}

/// The `fsGroup` case: a root that uid 1000 owns, with the group 65532 that
/// the service process runs as. The tests change the process's ids on one
/// thread only (raw syscalls), so they need root and run on Linux only.
#[cfg(target_os = "linux")]
mod fsgroup {
    use std::io::Write;
    use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use storage_durable::{DataRoot, DataRootError};
    use tracing_subscriber::fmt::MakeWriter;

    use super::Policy;

    const SERVICE_UID: u32 = 65532;

    /// Run `f` on a new thread that has dropped to `uid` and `gid`. Returns
    /// None (and prints a skip line) when the test process is not root.
    fn as_user<T: Send>(uid: u32, gid: u32, f: impl FnOnce() -> T + Send) -> Option<T> {
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skip: needs root");
            return None;
        }
        Some(std::thread::scope(|s| {
            s.spawn(move || unsafe {
                let zero: libc::c_long = 0;
                assert_eq!(
                    libc::syscall(libc::SYS_setgroups, zero, std::ptr::null::<libc::gid_t>()),
                    0
                );
                let gid = gid as libc::c_long;
                assert_eq!(libc::syscall(libc::SYS_setresgid, gid, gid, gid), 0);
                let uid = uid as libc::c_long;
                assert_eq!(libc::syscall(libc::SYS_setresuid, uid, uid, uid), 0);
                f()
            })
            .join()
            .unwrap()
        }))
    }

    /// A data root `data` in a `0755` parent. `data` is owned by uid 1000 and
    /// group 65532, and has `mode`. The returned tempdir keeps it alive.
    /// Returns None (and prints a skip line) when the test process is not
    /// root, before any privileged call.
    fn fsgroup_root(mode: u32) -> Option<(tempfile::TempDir, PathBuf)> {
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skip: needs root");
            return None;
        }
        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = temp.path().join("data");
        std::fs::create_dir(&path).unwrap();
        chown(&path, Some(1000), Some(SERVICE_UID)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        Some((temp, path))
    }

    /// A shared in-memory writer for a test subscriber.
    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Buffer {
        type Writer = Buffer;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn mode_and_uid(path: &std::path::Path) -> (u32, u32) {
        let metadata = std::fs::metadata(path).unwrap();
        (metadata.permissions().mode() & 0o777, metadata.uid())
    }

    #[test]
    fn fsgroup_root_opens_without_changing_its_mode_and_keeps_contents_private() {
        let Some((_temp, path)) = fsgroup_root(0o2775) else {
            return;
        };
        let open_path = path.clone();
        let Some(result) = as_user(SERVICE_UID, SERVICE_UID, move || {
            DataRoot::open(&open_path, Policy).map(|_| ())
        }) else {
            return;
        };
        result.unwrap();

        let root_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(root_mode, 0o2775, "the fsGroup root keeps its mode");
        for relative in ["wal", "wal/logs", "segments", "segments/logs", "tmp"] {
            assert_eq!(
                mode_and_uid(&path.join(relative)),
                (0o700, SERVICE_UID),
                "{relative} is private to the service user"
            );
        }
        assert_eq!(
            mode_and_uid(&path.join("layout.json")),
            (0o600, SERVICE_UID),
            "the manifest is private to the service user"
        );
    }

    #[test]
    fn fsgroup_root_open_writes_one_foreign_owned_log_line() {
        let Some((_temp, path)) = fsgroup_root(0o2775) else {
            return;
        };
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let Some(result) = as_user(SERVICE_UID, SERVICE_UID, move || {
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(writer)
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                DataRoot::open(&path, Policy).map(|_| ())
            })
        }) else {
            return;
        };
        result.unwrap();

        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("owned by another user"))
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "expected one foreign-owned line, got: {text}"
        );
        assert!(
            lines[0].contains("0700 subdirectories"),
            "the line names the privacy source: {}",
            lines[0]
        );
    }

    #[test]
    fn other_writable_foreign_root_is_still_refused_by_open() {
        let Some((_temp, path)) = fsgroup_root(0o2777) else {
            return;
        };
        let open_path = path.clone();
        let Some(error) = as_user(SERVICE_UID, SERVICE_UID, move || {
            DataRoot::open(&open_path, Policy).err()
        }) else {
            return;
        };
        match error {
            Some(DataRootError::Io { source, .. }) => {
                assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
            }
            other => panic!("expected an io error, got {other:?}"),
        }
        let root_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(root_mode, 0o2777, "a refused root is not changed");
    }
}
