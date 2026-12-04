use std::fs;
use std::io::{BufRead, Read};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use openapi_codegen::{
    generate_for_target, GenOptions, GeneratedOutput, Lang, RustTarget, TargetProfile,
};

const SPEC: &str = r##"{
  "openapi": "3.1.0",
  "info": { "title": "NDJSON upload cancel", "version": "1.0.0" },
  "paths": {
    "/items": {
      "post": {
        "operationId": "uploadItems",
        "requestBody": { "required": true, "content": { "application/x-ndjson": { "schema": { "$ref": "#/components/schemas/Item" } } } },
        "responses": { "204": { "description": "stored" } }
      }
    }
  },
  "components": {
    "schemas": {
      "Item": { "type": "object", "properties": { "id": { "type": "integer" } }, "required": ["id"] }
    }
  }
}"##;

/// The consumer uploads an endless NDJSON stream of items, one item each 100 ms.
/// It cancels or sets a deadline after 300 ms, then holds stdin open.
const CONSUMER: &str = r#"use std::io::{Read, Write};
use std::time::Duration;

use generated_ndjson_cancel::client::{CallOptions, CancelToken, Client, ClientError};
use generated_ndjson_cancel::models::Item;

struct Slow(i64);

impl Iterator for Slow {
    type Item = Item;

    fn next(&mut self) -> Option<Item> {
        std::thread::sleep(Duration::from_millis(100));
        self.0 += 1;
        Some(Item { id: self.0 })
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("mode");
    let base_url = args.next().expect("base url");
    let client = Client::new(base_url);
    match mode.as_str() {
        "cancel" => {
            let token = CancelToken::new();
            let remote = token.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                remote.cancel();
            });
            let options = CallOptions {
                cancel: Some(token),
                ..Default::default()
            };
            match client.upload_items_with(Slow(0), options) {
                Err(ClientError::Cancelled) => println!("cancelled"),
                Err(err) => println!("other {err}"),
                Ok(()) => println!("ok"),
            }
        }
        "deadline" => {
            let options = CallOptions {
                deadline: Some(Duration::from_millis(300)),
                ..Default::default()
            };
            match client.upload_items_with(Slow(0), options) {
                Err(ClientError::DeadlineExceeded(_)) => println!("deadline"),
                Err(err) => println!("other {err}"),
                Ok(()) => println!("ok"),
            }
        }
        other => panic!("unknown mode {other}"),
    }
    std::io::stdout().flush().expect("flush consumer line");
    std::io::stdin().read_to_end(&mut Vec::new()).expect("hold until stdin closes");
}
"#;

fn opts(target: TargetProfile) -> GenOptions {
    GenOptions::new(Lang::Rust, PathBuf::new(), PathBuf::new(), "createClient")
        .with_target(target)
        .with_emit_hooks(false)
}

fn temp_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "openapi-codegen-{label}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&path).expect("create ndjson-cancel temp directory");
    path
}

fn materialize(output: &GeneratedOutput, path: &Path) {
    output.write_to_dir(path).expect("write generated output");
    assert!(path.join(".openapi-codegen.json").is_file());
}

fn assert_success(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what}: exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Reads one request head (up to the blank line) from the stream.
fn read_head(stream: &mut std::net::TcpStream) {
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).expect("read stub request head");
        if n == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..n]);
    }
}

/// Accepts every connection, counts it, and never answers. Each connection has
/// its own thread that reads until the client closes it (0 bytes or an error),
/// then counts it as closed. The upload is still running when the close happens.
fn slow_server(count: Arc<AtomicUsize>, closed: Arc<AtomicUsize>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow server");
    let addr = listener.local_addr().expect("slow server address");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accept slow request");
            read_head(&mut stream);
            count.fetch_add(1, Ordering::SeqCst);
            let closed = Arc::clone(&closed);
            thread::spawn(move || {
                let mut buf = [0u8; 256];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                closed.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    addr
}

/// Starts the consumer and keeps its stdin open, so a leaked connection or
/// helper thread of the client stays alive until the test closes stdin.
fn run_held(binary: &Path, mode: &str, addr: SocketAddr) -> std::process::Child {
    Command::new(binary)
        .arg(mode)
        .arg(format!("http://{addr}"))
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn held generated ndjson-cancel consumer")
}

/// Waits up to 5 s until the counter reaches `want`.
fn wait_for(counter: &AtomicUsize, want: usize) {
    let start = std::time::Instant::now();
    while counter.load(Ordering::SeqCst) < want {
        if start.elapsed() > std::time::Duration::from_secs(5) {
            panic!(
                "server saw {} closed connections, wanted {want}",
                counter.load(Ordering::SeqCst)
            );
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Checks the first stdout line of a held consumer.
fn first_line(child: &mut std::process::Child, want: &str) {
    let stdout = child.stdout.take().expect("consumer stdout");
    let mut line = String::new();
    std::io::BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read consumer line");
    assert_eq!(line.trim(), want);
}

#[test]
fn generated_rust_client_ndjson_upload_cancel_and_deadline() {
    let root = temp_dir("ndjson-cancel");
    let source = root.join("src");
    let target = TargetProfile::Rust(RustTarget::Rust2021);
    let generated = generate_for_target(SPEC, &opts(target), target)
        .expect("generate Rust NDJSON upload client");
    materialize(&generated, &source);
    fs::rename(source.join("mod.rs"), source.join("lib.rs")).expect("install Rust lib root");
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "generated_ndjson_cancel"
version = "0.0.0"
edition = "2021"

[dependencies]
reqwest = { version = "0.12", features = ["blocking", "json", "stream"] }
futures-util = { version = "=0.3.32", default-features = false, features = ["std"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tokio = { version = "1", features = ["rt", "time"] }
"#,
    )
    .expect("write generated Rust manifest");
    crate::workspace_lock::pin_generated_dependency_lock(&root);
    fs::write(source.join("main.rs"), CONSUMER).expect("write generated Rust consumer");
    let build = Command::new("cargo")
        .arg("build")
        .arg("--quiet")
        .arg("--offline")
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .output()
        .expect("spawn cargo build for generated NDJSON upload client");
    assert_success(&build, "compile generated Rust NDJSON upload client");

    let binary = root.join("target/debug/generated_ndjson_cancel");
    let count = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicUsize::new(0));
    let slow = slow_server(Arc::clone(&count), Arc::clone(&closed));

    // (a) A cancel from another thread ends an upload that never gets an answer.
    //     The server sees the client close the connection while the upload runs.
    //     With the old blocking body, the helper thread keeps the connection open.
    let mut child = run_held(&binary, "cancel", slow);
    first_line(&mut child, "cancelled");
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "cancel upload sent one request"
    );
    wait_for(&closed, 1);
    drop(child.stdin.take());
    assert!(child.wait().expect("wait for cancel consumer").success());

    // (b) A deadline ends an upload that never gets an answer, on the same server.
    //     The request is sent once: the counter goes from 1 to 2, no re-send.
    let mut child = run_held(&binary, "deadline", slow);
    first_line(&mut child, "deadline");
    assert_eq!(
        count.load(Ordering::SeqCst),
        2,
        "deadline upload sent one request"
    );
    wait_for(&closed, 2);
    drop(child.stdin.take());
    assert!(child.wait().expect("wait for deadline consumer").success());

    let _ = fs::remove_dir_all(&root);
}
