use std::fs;
use std::path::{Path, PathBuf};

/// Files whose generated temp crates must start from the inventory lock.
const FILES: [&str; 8] = [
    "file_bearer_auth.rs",
    "managed_auth_rs.rs",
    "ndjson_rust_client.rs",
    "ndjson_upload_cancel.rs",
    "operation_selection.rs",
    "rust_deadline_cancel.rs",
    "rust_retry.rs",
    "rust_typed_errors.rs",
];

fn inventory_lock_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci/generated-rust-dependencies/Cargo.lock")
}

/// Copies the inventory lock into a generated temp crate. The temp crate then
/// resolves the locked versions, so a yanked crates.io version does not break
/// the offline build.
pub(crate) fn pin_generated_dependency_lock(root: &Path) {
    fs::copy(inventory_lock_path(), root.join("Cargo.lock"))
        .expect("copy generated dependency lock");
}

#[test]
fn pin_generated_dependency_lock_copies_the_inventory_lock() {
    let dir = std::env::temp_dir().join(format!("openapi-codegen-lock-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");

    pin_generated_dependency_lock(&dir);

    let copied = fs::read(dir.join("Cargo.lock")).expect("read copied lock");
    let expected = fs::read(inventory_lock_path()).expect("read inventory lock");
    assert_eq!(copied, expected);

    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn generated_rust_manifests_pin_the_inventory_lock() {
    let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/it");

    for name in FILES {
        let text = fs::read_to_string(tests_dir.join(name)).expect("read test file");
        let manifests = text.matches(r#"root.join("Cargo.toml")"#).count();
        let pins = text.matches("pin_generated_dependency_lock(&root)").count();
        assert!(manifests >= 1, "{name}: no generated Rust manifest found");
        assert_eq!(
            pins, manifests,
            "{name}: every generated manifest must pin the inventory lock"
        );
        assert!(
            !text.contains("rustls-tls"),
            "{name}: the TLS backend must stay the default"
        );
        assert!(
            !text.contains(r#"default-features = false, features = ["blocking""#),
            "{name}: the reqwest default features must stay"
        );
    }

    let inventory =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci/generated-rust-dependencies");
    let manifest =
        fs::read_to_string(inventory.join("Cargo.toml")).expect("read inventory manifest");
    assert!(
        manifest.contains(r#""stream""#),
        "inventory must enable reqwest stream"
    );
    assert!(
        manifest.contains("futures-util"),
        "inventory must name futures-util"
    );
    let lock = fs::read_to_string(inventory.join("Cargo.lock")).expect("read inventory lock");
    assert!(
        lock.contains(r#"name = "wasm-streams""#),
        "inventory lock must hold wasm-streams"
    );
}
