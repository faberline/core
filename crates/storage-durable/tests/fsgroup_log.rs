//! The one-line log of `DataRoot::open` for an `fsGroup` root (issue #723).
//!
//! This test is the only test of its binary, so it is the only test of its
//! process. Another test in the same process can hit the `info!` callsite of
//! `DataRoot::open` with no subscriber, and `tracing` can then keep a cached
//! "never" interest for it. A binary of its own avoids that.
#![cfg(target_os = "linux")]

use std::io::Write;
use std::os::unix::fs::{chown, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use storage_durable::{DataRoot, DataRootError, DataRootPolicy};
use tracing_subscriber::fmt::MakeWriter;

const SERVICE_UID: u32 = 65532;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    version: u32,
}

#[derive(Clone)]
struct Policy;

impl DataRootPolicy for Policy {
    type Manifest = Manifest;

    fn product_name(&self) -> &'static str {
        "fixture"
    }

    fn directories(&self) -> &'static [&'static str] {
        &["wal/logs", "tmp"]
    }

    fn legacy_markers(&self) -> &'static [&'static str] {
        &["legacy.data"]
    }

    fn create_manifest(&self, _root: &Path) -> Result<Self::Manifest, DataRootError> {
        Ok(Manifest { version: 1 })
    }

    fn validate_manifest(&self, _manifest: &Self::Manifest) -> Result<(), DataRootError> {
        Ok(())
    }

    fn legacy_error(&self, marker: &Path) -> DataRootError {
        DataRootError::other(format!("legacy fixture data at {}", marker.display()))
    }
}

/// A shared in-memory writer for the test subscriber.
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

#[test]
fn fsgroup_root_open_writes_one_foreign_owned_log_line() {
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("skip: needs root");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = temp.path().join("data");
    std::fs::create_dir(&path).unwrap();
    chown(&path, Some(1000), Some(SERVICE_UID)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o2775)).unwrap();

    let buffer = Buffer::default();
    let writer = buffer.clone();
    let result = std::thread::scope(|s| {
        s.spawn(move || unsafe {
            let zero: libc::c_long = 0;
            assert_eq!(
                libc::syscall(libc::SYS_setgroups, zero, std::ptr::null::<libc::gid_t>()),
                0
            );
            let gid = SERVICE_UID as libc::c_long;
            assert_eq!(libc::syscall(libc::SYS_setresgid, gid, gid, gid), 0);
            assert_eq!(libc::syscall(libc::SYS_setresuid, gid, gid, gid), 0);
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .with_writer(writer)
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                DataRoot::open(&path, Policy).map(|_| ())
            })
        })
        .join()
        .unwrap()
    });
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
