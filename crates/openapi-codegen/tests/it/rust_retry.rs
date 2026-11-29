use std::fs;
use std::io::{Read, Write};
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
  "info": { "title": "Retry", "version": "1.0.0" },
  "paths": {
    "/safe": {
      "get": {
        "operationId": "safeRead",
        "x-retry-class": "safe-read",
        "responses": {
          "200": { "description": "ok", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Pong" } } } }
        }
      }
    },
    "/never": {
      "get": {
        "operationId": "neverRetry",
        "x-retry-class": "non-retryable",
        "responses": {
          "200": { "description": "ok", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Pong" } } } }
        }
      }
    },
    "/keyed": {
      "get": {
        "operationId": "keyed",
        "x-retry-class": "idempotency-key",
        "parameters": [{ "name": "Idempotency-Key", "in": "header", "required": false, "schema": { "type": "string" } }],
        "responses": {
          "200": { "description": "ok", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Pong" } } } }
        }
      }
    },
    "/plain": {
      "get": {
        "operationId": "plain",
        "responses": {
          "200": { "description": "ok", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Pong" } } } }
        }
      }
    }
  },
  "components": {
    "schemas": {
      "Pong": { "type": "object", "properties": { "ok": { "type": "boolean" } }, "required": ["ok"] }
    }
  }
}"##;

/// Body is `{"ok":true}`, 11 bytes.
const FAST_REPLY: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";

/// A transient failure with no body.
const FAIL_REPLY: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

const CONSUMER: &str = r#"use std::time::Duration;

use generated_retry::client::{CallOptions, CancelToken, Client, ClientError, RetryPolicy, TransportPolicy};

fn retrying() -> TransportPolicy {
    TransportPolicy {
        retry: Some(RetryPolicy { max_attempts: 3, delay: |_| Duration::from_millis(1), ..RetryPolicy::default() }),
        ..TransportPolicy::default()
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("mode");
    let base_url = args.next().expect("base url");
    let client = if mode.ends_with("_policy") {
        Client::with_policy(base_url, retrying())
    } else {
        Client::new(base_url)
    };
    match mode.as_str() {
        "safe_policy" | "safe_nopolicy" => match client.safe_read() {
            Ok(pong) => println!("ok {}", pong.ok),
            Err(_) => println!("err"),
        },
        "never_policy" => match client.never_retry() {
            Ok(pong) => println!("ok {}", pong.ok),
            Err(_) => println!("err"),
        },
        "keyed_nokey_policy" => match client.keyed(None) {
            Ok(pong) => println!("ok {}", pong.ok),
            Err(_) => println!("err"),
        },
        "keyed_key_policy" => match client.keyed(Some("k1".to_string())) {
            Ok(pong) => println!("ok {}", pong.ok),
            Err(_) => println!("err"),
        },
        "plain_policy" => match client.plain() {
            Ok(pong) => println!("ok {}", pong.ok),
            Err(_) => println!("err"),
        },
        "deadline_policy" => {
            let options = CallOptions {
                deadline: Some(Duration::from_millis(50)),
                ..Default::default()
            };
            match client.safe_read_with(options) {
                Err(ClientError::DeadlineExceeded(_)) => println!("deadline"),
                Err(err) => println!("other {err}"),
                Ok(pong) => println!("ok {}", pong.ok),
            }
        }
        "cancel_policy" => {
            let token = CancelToken::new();
            let remote = token.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                remote.cancel();
            });
            let options = CallOptions {
                cancel: Some(token),
                ..Default::default()
            };
            match client.safe_read_with(options) {
                Err(ClientError::Cancelled) => println!("cancelled"),
                Err(err) => println!("other {err}"),
                Ok(pong) => println!("ok {}", pong.ok),
            }
        }
        other => panic!("unknown mode {other}"),
    }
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
        "openapi-codegen-retry-{label}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&path).expect("create retry temp directory");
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

/// Counts each request. The first `fail_first` requests get a 503; the rest get `{"ok":true}`.
fn flaky_server(count: Arc<AtomicUsize>, fail_first: usize) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind flaky server");
    let addr = listener.local_addr().expect("flaky server address");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accept flaky request");
            read_head(&mut stream);
            let seen = count.fetch_add(1, Ordering::SeqCst);
            if seen < fail_first {
                stream.write_all(FAIL_REPLY).expect("write failed reply");
            } else {
                stream.write_all(FAST_REPLY).expect("write fast reply");
            }
        }
    });
    addr
}

/// Accepts every connection, counts it, and never answers. Each stream is
/// kept open, so the client waits until its own deadline or cancel ends the call.
fn slow_server(count: Arc<AtomicUsize>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow server");
    let addr = listener.local_addr().expect("slow server address");
    thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.expect("accept slow request");
            read_head(&mut stream);
            count.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    addr
}

fn run(binary: &Path, mode: &str, addr: SocketAddr) -> Output {
    Command::new(binary)
        .arg(mode)
        .arg(format!("http://{addr}"))
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .output()
        .expect("spawn generated retry consumer")
}

#[test]
fn generated_rust_client_retry_hooks() {
    let root = temp_dir("rust");
    let source = root.join("src");
    let target = TargetProfile::Rust(RustTarget::Rust2021);
    let generated =
        generate_for_target(SPEC, &opts(target), target).expect("generate Rust retry client");
    materialize(&generated, &source);
    fs::rename(source.join("mod.rs"), source.join("lib.rs")).expect("install Rust lib root");
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "generated_retry"
version = "0.0.0"
edition = "2021"

[dependencies]
reqwest = { version = "0.12", features = ["blocking", "json"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
"#,
    )
    .expect("write generated Rust manifest");
    fs::write(source.join("main.rs"), CONSUMER).expect("write generated Rust consumer");
    let build = Command::new("cargo")
        .arg("build")
        .arg("--quiet")
        .arg("--offline")
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .output()
        .expect("spawn cargo build for generated retry client");
    assert_success(&build, "compile generated Rust retry client");

    let binary = root.join("target/debug/generated_retry");

    // Each case: a fresh server, its request count, and the expected output.
    let cases: [(&str, usize, usize, &str); 6] = [
        // (mode, fail_first, expected requests, expected stdout)
        ("safe_policy", 1, 2, "ok true"),
        ("never_policy", 1, 1, "err"),
        ("keyed_nokey_policy", 1, 1, "err"),
        ("keyed_key_policy", 1, 2, "ok true"),
        ("safe_nopolicy", 1, 1, "err"),
        ("plain_policy", 1, 1, "err"),
    ];
    for (mode, fail_first, expected, stdout) in cases {
        let count = Arc::new(AtomicUsize::new(0));
        let addr = flaky_server(Arc::clone(&count), fail_first);
        let out = run(&binary, mode, addr);
        assert_success(&out, mode);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            stdout,
            "{mode}"
        );
        assert_eq!(
            count.load(Ordering::SeqCst),
            expected,
            "{mode} request count"
        );
    }

    // A deadline ends a call that never gets an answer, after one request.
    let count = Arc::new(AtomicUsize::new(0));
    let slow = slow_server(Arc::clone(&count));
    let out = run(&binary, "deadline_policy", slow);
    assert_success(&out, "deadline_policy");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "deadline");
    assert_eq!(count.load(Ordering::SeqCst), 1, "deadline sent one request");

    // A cancel ends a call that never gets an answer, after one request.
    let count = Arc::new(AtomicUsize::new(0));
    let slow = slow_server(Arc::clone(&count));
    let out = run(&binary, "cancel_policy", slow);
    assert_success(&out, "cancel_policy");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "cancelled");
    assert_eq!(count.load(Ordering::SeqCst), 1, "cancel sent one request");

    let _ = fs::remove_dir_all(&root);
}

/// A consumer for the bounded policy. It runs one mode on a fake clock and prints
/// `<outcome>|<sleeps in ns, comma separated>`.
const RETRY_AFTER_CONSUMER: &str = r#"use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use generated_retry_after::client::{CallOptions, CancelToken, Client, ClientError, RetryClock, RetryPolicy, TransportPolicy};

static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn base() -> Instant {
    *BASE.get_or_init(Instant::now)
}

#[derive(Default)]
struct FakeClock {
    elapsed: Mutex<Duration>,
    sleeps: Mutex<Vec<Duration>>,
    randoms: Mutex<Vec<f64>>,
    cancel: Mutex<Option<CancelToken>>,
}

impl std::fmt::Debug for FakeClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeClock")
    }
}

impl RetryClock for FakeClock {
    fn now(&self) -> Instant {
        base() + *self.elapsed.lock().unwrap()
    }
    fn wall(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(784_111_777) + *self.elapsed.lock().unwrap()
    }
    fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(duration);
        *self.elapsed.lock().unwrap() += duration;
        if let Some(token) = self.cancel.lock().unwrap().as_ref() {
            token.cancel();
        }
    }
    fn random(&self) -> f64 {
        let mut randoms = self.randoms.lock().unwrap();
        if randoms.is_empty() { 0.0 } else { randoms.remove(0) }
    }
}

fn slow_delay(_attempt: u32) -> Duration {
    Duration::from_millis(500)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("mode");
    let base_url = args.next().expect("base url");

    if mode == "defaults" {
        let d = RetryPolicy::default();
        println!(
            "defaults|{} {} {} {} {}",
            d.max_attempts,
            d.base_delay.as_nanos(),
            d.max_delay.as_nanos(),
            d.jitter,
            (d.delay)(2).as_nanos()
        );
        return;
    }

    let fake = Arc::new(FakeClock::default());
    let mut policy = RetryPolicy {
        max_attempts: 3,
        jitter: 0.0,
        clock: fake.clone(),
        ..RetryPolicy::default()
    };
    let mut options = CallOptions::default();
    match mode.as_str() {
        "ra_seconds" | "ra_date" | "safe_5xx" | "bad_ra" | "neg_ra" | "no_401" | "no_404" | "no_500" => {}
        "cap" => policy.max_delay = Duration::from_secs(5),
        "exponential" => {
            policy.base_delay = Duration::from_millis(100);
            policy.max_delay = Duration::from_millis(250);
        }
        "jitter" => {
            policy.base_delay = Duration::from_secs(1);
            policy.jitter = 0.2;
            fake.randoms.lock().unwrap().extend([0.0, 0.999]);
        }
        "deadline" => options.deadline = Some(Duration::from_secs(1)),
        "deadline_fits" => options.deadline = Some(Duration::from_secs(10)),
        "cancel" => {
            let token = CancelToken::new();
            *fake.cancel.lock().unwrap() = Some(token.clone());
            options.cancel = Some(token);
        }
        "custom_delay" => policy.delay = slow_delay,
        other => panic!("unknown mode {other}"),
    }

    let transport = TransportPolicy {
        retry: Some(policy),
        ..TransportPolicy::default()
    };
    let client = Client::with_policy(base_url, transport);
    let outcome = match client.safe_read_with(options) {
        Ok(pong) => format!("ok {}", pong.ok),
        Err(ClientError::DeadlineExceeded(_)) => "deadline".to_string(),
        Err(ClientError::Cancelled) => "cancelled".to_string(),
        Err(_) => "err".to_string(),
    };
    let sleeps: Vec<String> = fake
        .sleeps
        .lock()
        .unwrap()
        .iter()
        .map(|d| d.as_nanos().to_string())
        .collect();
    println!("{outcome}|{}", sleeps.join(","));
}
"#;

/// Like `flaky_server`, but request number `n` gets `replies[n]`. The last reply repeats.
fn script_server(count: Arc<AtomicUsize>, replies: Vec<Vec<u8>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind script server");
    let addr = listener.local_addr().expect("script server address");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accept script request");
            read_head(&mut stream);
            let seen = count.fetch_add(1, Ordering::SeqCst);
            stream
                .write_all(&replies[seen.min(replies.len() - 1)])
                .expect("write scripted reply");
        }
    });
    addr
}

/// An HTTP/1.1 reply with no body. `retry_after` adds a `Retry-After` header.
fn reply(status: &str, retry_after: Option<&str>) -> Vec<u8> {
    let mut text = format!("HTTP/1.1 {status}\r\n");
    if let Some(value) = retry_after {
        text.push_str(&format!("Retry-After: {value}\r\n"));
    }
    text.push_str("Content-Length: 0\r\nConnection: close\r\n\r\n");
    text.into_bytes()
}

#[test]
fn generated_rust_client_retry_after() {
    let root = temp_dir("rust-after");
    let source = root.join("src");
    let target = TargetProfile::Rust(RustTarget::Rust2021);
    let generated =
        generate_for_target(SPEC, &opts(target), target).expect("generate Rust retry-after client");
    materialize(&generated, &source);
    fs::rename(source.join("mod.rs"), source.join("lib.rs")).expect("install Rust lib root");
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "generated_retry_after"
version = "0.0.0"
edition = "2021"

[dependencies]
reqwest = { version = "0.12", features = ["blocking", "json"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
"#,
    )
    .expect("write generated Rust retry-after manifest");
    fs::write(source.join("main.rs"), RETRY_AFTER_CONSUMER)
        .expect("write generated Rust retry-after consumer");
    let build = Command::new("cargo")
        .arg("build")
        .arg("--quiet")
        .arg("--offline")
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .output()
        .expect("spawn cargo build for generated retry-after client");
    assert_success(&build, "compile generated Rust retry-after client");

    let binary = root.join("target/debug/generated_retry_after");

    // Each case: mode, server replies (the last repeats), expected requests, expected stdout.
    let ok_reply = FAST_REPLY.to_vec();
    let cases: Vec<(&str, Vec<Vec<u8>>, usize, &str)> = vec![
        (
            "ra_seconds",
            vec![reply("429 Too Many Requests", Some("2")), ok_reply.clone()],
            2,
            "ok true|2000000000",
        ),
        (
            "ra_date",
            vec![
                reply(
                    "429 Too Many Requests",
                    Some("Sun, 06 Nov 1994 08:49:40 GMT"),
                ),
                ok_reply.clone(),
            ],
            2,
            "ok true|3000000000",
        ),
        (
            "safe_5xx",
            vec![reply("503 Service Unavailable", None), ok_reply.clone()],
            2,
            "ok true|100000000",
        ),
        (
            "cap",
            vec![
                reply("429 Too Many Requests", Some("3600")),
                ok_reply.clone(),
            ],
            2,
            "ok true|5000000000",
        ),
        (
            "exponential",
            vec![reply("503 Service Unavailable", None)],
            3,
            "err|100000000,200000000",
        ),
        (
            "deadline",
            vec![reply("503 Service Unavailable", Some("30"))],
            1,
            "deadline|",
        ),
        (
            "deadline_fits",
            vec![reply("503 Service Unavailable", None), ok_reply.clone()],
            2,
            "ok true|100000000",
        ),
        (
            "cancel",
            vec![reply("503 Service Unavailable", None)],
            1,
            "cancelled|100000000",
        ),
        ("no_401", vec![reply("401 Unauthorized", None)], 1, "err|"),
        ("no_404", vec![reply("404 Not Found", None)], 1, "err|"),
        (
            "no_500",
            vec![reply("500 Internal Server Error", None), ok_reply.clone()],
            1,
            "err|",
        ),
        (
            "bad_ra",
            vec![
                reply("503 Service Unavailable", Some("soon")),
                ok_reply.clone(),
            ],
            2,
            "ok true|100000000",
        ),
        (
            "neg_ra",
            vec![reply("429 Too Many Requests", Some("-1")), ok_reply.clone()],
            2,
            "ok true|100000000",
        ),
        (
            "custom_delay",
            vec![reply("503 Service Unavailable", None), ok_reply.clone()],
            2,
            "ok true|500000000",
        ),
    ];
    for (mode, replies, expected, stdout) in cases {
        let count = Arc::new(AtomicUsize::new(0));
        let addr = script_server(Arc::clone(&count), replies);
        let out = run(&binary, mode, addr);
        assert_success(&out, mode);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            stdout,
            "{mode}"
        );
        assert_eq!(
            count.load(Ordering::SeqCst),
            expected,
            "{mode} request count"
        );
    }

    // Jitter: base 1 s, jitter 0.2, randoms 0.0 then 0.999. Each delay lies in [d * 0.8, d].
    let count = Arc::new(AtomicUsize::new(0));
    let addr = script_server(
        Arc::clone(&count),
        vec![reply("503 Service Unavailable", None)],
    );
    let out = run(&binary, "jitter", addr);
    assert_success(&out, "jitter");
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (head, nums) = text.split_once('|').expect("jitter output has a separator");
    assert_eq!(head, "err", "{text}");
    let sleeps: Vec<u128> = nums
        .split(',')
        .map(|n| n.parse().expect("sleep in nanoseconds"))
        .collect();
    assert_eq!(sleeps.len(), 2, "{text}");
    assert!(
        sleeps[0].abs_diff(800_000_000) <= 1000,
        "first jitter delay: {text}"
    );
    assert!(
        sleeps[1].abs_diff(1_999_600_000) <= 1000,
        "second jitter delay: {text}"
    );
    assert_eq!(count.load(Ordering::SeqCst), 3, "jitter request count");

    // The defaults: 3 attempts, base 100 ms, cap 5 s, jitter 0.2, delay(2) = 200 ms. No request.
    let count = Arc::new(AtomicUsize::new(0));
    let addr = script_server(Arc::clone(&count), vec![ok_reply.clone()]);
    let out = run(&binary, "defaults", addr);
    assert_success(&out, "defaults");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "defaults|3 100000000 5000000000 0.2 200000000"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0, "defaults sent no request");

    let _ = fs::remove_dir_all(&root);
}
