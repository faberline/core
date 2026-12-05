use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use openapi_codegen::{
    generate_for_target, generate_for_target_with_file_bearer_auth, FileBearerAuth,
    FileBearerScheme, GenOptions, GeneratedOutput, Lang, RustTarget, TargetProfile,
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
        .expect("spawn cargo build for generated retry client");
    assert_success(&build, "compile generated Rust retry client");

    let binary = root.join("target/debug/generated_retry");

    // Each case: a fresh server, its request count, and the expected output.
    let cases: [(&str, usize, usize, &str); 6] = [
        // (mode, fail_first, expected requests, expected stdout)
        ("safe_policy", 1, 2, "ok true"),
        ("never_policy", 1, 1, "err"),
        ("keyed_nokey_policy", 1, 2, "ok true"),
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
tokio = { version = "1", features = ["rt", "time"] }
"#,
    )
    .expect("write generated Rust retry-after manifest");
    crate::workspace_lock::pin_generated_dependency_lock(&root);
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

const REFRESH_CONSUMER: &str = r#"use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use generated_refresh::client::{CallOptions, Client, ClientError, RetryClock, RetryPolicy, TransportPolicy};

/// Time stands still until the flag file exists; then the clock jumps 10 s.
#[derive(Debug)]
struct JumpClock {
    flag: PathBuf,
    start: Instant,
}

impl RetryClock for JumpClock {
    fn now(&self) -> Instant {
        if self.flag.exists() { self.start + Duration::from_secs(10) } else { self.start }
    }
    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }
    fn sleep(&self, _duration: Duration) {}
    fn random(&self) -> f64 {
        0.0
    }
}

fn line<T>(result: Result<T, ClientError>, ok: impl Fn(&T) -> String) -> String {
    match result {
        Ok(value) => ok(&value),
        Err(ClientError::DeadlineExceeded(_)) => "deadline".to_string(),
        Err(_) => "err".to_string(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args[1].as_str();
    let base_url = args[2].clone();
    let token_path = PathBuf::from(&args[3]);
    let flag_path = PathBuf::from(&args[4]);
    fs::write(&token_path, "old\n").expect("write old token");
    let _ = fs::remove_file(&flag_path);
    let client = match mode {
        "deadline_spent" => Client::with_policy(
            base_url,
            TransportPolicy {
                retry: Some(RetryPolicy {
                    clock: Arc::new(JumpClock { flag: flag_path.clone(), start: Instant::now() }),
                    ..RetryPolicy::default()
                }),
                ..TransportPolicy::default()
            },
        ),
        "fixed_token_401" => Client::new(base_url)
            .with_default_header("Authorization", "Bearer fixed")
            .expect("fixed header"),
        _ => Client::new(base_url),
    };
    let text = match mode {
        "safe_401_200" | "safe_401_401" | "safe_404" | "fixed_token_401" | "ineligible_401" => {
            line(client.safe_read(), |p| format!("ok {}", p.ok))
        }
        "never_401" => line(client.never_retry(), |p| format!("ok {}", p.ok)),
        "plain_401" => line(client.plain(), |p| format!("ok {}", p.ok)),
        "keyed_nokey_401" => line(client.keyed(None), |p| format!("ok {}", p.ok)),
        "keyed_empty_401" => line(client.keyed(Some(String::new())), |p| format!("ok {}", p.ok)),
        "keyed_key_401_200" => line(client.keyed(Some("k1".to_string())), |p| format!("ok {}", p.ok)),
        "deadline_first" | "deadline_second" | "deadline_spent" => {
            let deadline = if mode == "deadline_spent" { Duration::from_secs(5) } else { Duration::from_millis(400) };
            let options = CallOptions { deadline: Some(deadline), ..Default::default() };
            line(client.safe_read_with(options), |p| format!("ok {}", p.ok))
        }
        other => panic!("unknown mode {other}"),
    };
    println!("{text}");
}
"#;

const ELIGIBLE_BASE: &str = "http://svc.apps.svc.cluster.local";

type AuthLog = Arc<Mutex<Vec<Option<String>>>>;

/// What the stub does just before it writes a 401 reply.
#[derive(Clone, Copy)]
enum Hook {
    Nothing,
    WriteNewToken,
    CreateFlag,
}

struct RefreshCase {
    mode: &'static str,
    replies: Vec<Vec<u8>>,
    delays_ms: Vec<u64>,
    hook: Hook,
    eligible: bool,
    expected_count: usize,
    expected_values: Vec<Option<&'static str>>,
    expected_stdout: &'static str,
}

fn refresh_cases() -> Vec<RefreshCase> {
    let unauthorized = || reply("401 Unauthorized", None);
    let fast = || FAST_REPLY.to_vec();
    let case = |mode,
                replies,
                delays_ms,
                hook,
                eligible,
                expected_count,
                expected_values,
                expected_stdout| RefreshCase {
        mode,
        replies,
        delays_ms,
        hook,
        eligible,
        expected_count,
        expected_values,
        expected_stdout,
    };
    let old = Some("Bearer old");
    let new = Some("Bearer new");
    vec![
        case(
            "safe_401_200",
            vec![unauthorized(), fast()],
            vec![],
            Hook::WriteNewToken,
            true,
            2,
            vec![old, new],
            "ok true",
        ),
        case(
            "safe_401_401",
            vec![unauthorized(), unauthorized()],
            vec![],
            Hook::WriteNewToken,
            true,
            2,
            vec![old, new],
            "err",
        ),
        case(
            "never_401",
            vec![unauthorized()],
            vec![],
            Hook::Nothing,
            true,
            1,
            vec![old],
            "err",
        ),
        case(
            "plain_401",
            vec![unauthorized()],
            vec![],
            Hook::Nothing,
            true,
            1,
            vec![old],
            "err",
        ),
        case(
            "keyed_nokey_401",
            vec![unauthorized(), fast()],
            vec![],
            Hook::WriteNewToken,
            true,
            2,
            vec![old, new],
            "ok true",
        ),
        case(
            "keyed_empty_401",
            vec![unauthorized()],
            vec![],
            Hook::Nothing,
            true,
            1,
            vec![old],
            "err",
        ),
        case(
            "keyed_key_401_200",
            vec![unauthorized(), fast()],
            vec![],
            Hook::WriteNewToken,
            true,
            2,
            vec![old, new],
            "ok true",
        ),
        case(
            "deadline_first",
            vec![fast()],
            vec![1500],
            Hook::Nothing,
            true,
            1,
            vec![old],
            "deadline",
        ),
        case(
            "deadline_second",
            vec![unauthorized(), fast()],
            vec![100, 1500],
            Hook::WriteNewToken,
            true,
            2,
            vec![old, new],
            "deadline",
        ),
        case(
            "deadline_spent",
            vec![unauthorized()],
            vec![],
            Hook::CreateFlag,
            true,
            1,
            vec![old],
            "deadline",
        ),
        case(
            "fixed_token_401",
            vec![unauthorized()],
            vec![],
            Hook::Nothing,
            true,
            1,
            vec![Some("Bearer fixed")],
            "err",
        ),
        case(
            "ineligible_401",
            vec![unauthorized()],
            vec![],
            Hook::Nothing,
            false,
            1,
            vec![None],
            "err",
        ),
        case(
            "safe_404",
            vec![reply("404 Not Found", None)],
            vec![],
            Hook::Nothing,
            true,
            1,
            vec![old],
            "err",
        ),
    ]
}

/// Reads one request head and returns it as text.
fn read_head_text(stream: &mut std::net::TcpStream) -> String {
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream
            .read(&mut chunk)
            .expect("read auth stub request head");
        if n == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// Request `n` gets `replies[n]` (the last reply repeats). It sleeps `delays_ms[n]` first when
/// given, and runs `on_401` just before it writes a 401. It logs each request's `Authorization`
/// values, joined with `, `, so a second line shows up as a second value.
fn auth_script_server(
    replies: Vec<Vec<u8>>,
    delays_ms: Vec<u64>,
    on_401: Box<dyn Fn() + Send>,
) -> (SocketAddr, Arc<AtomicUsize>, AuthLog) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind auth script server");
    let addr = listener.local_addr().expect("auth script server address");
    let count = Arc::new(AtomicUsize::new(0));
    let log: AuthLog = Arc::new(Mutex::new(Vec::new()));
    let (count_for_thread, log_for_thread) = (Arc::clone(&count), Arc::clone(&log));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accept auth script request");
            let head = read_head_text(&mut stream);
            let values: Vec<&str> = head
                .lines()
                .filter_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("authorization")
                            .then_some(value.trim())
                    })
                })
                .collect();
            log_for_thread
                .lock()
                .expect("lock auth log")
                .push((!values.is_empty()).then(|| values.join(", ")));
            let seen = count_for_thread.fetch_add(1, Ordering::SeqCst);
            if let Some(ms) = delays_ms.get(seen) {
                thread::sleep(std::time::Duration::from_millis(*ms));
            }
            let index = seen.min(replies.len() - 1);
            if replies[index].starts_with(b"HTTP/1.1 401") {
                on_401();
            }
            // The client may have given up at its deadline; a failed write is not a test failure.
            let _ = stream.write_all(&replies[index]);
        }
    });
    (addr, count, log)
}

fn run_refresh(
    binary: &Path,
    mode: &str,
    base_url: &str,
    token_path: &Path,
    flag_path: &Path,
    proxy: Option<SocketAddr>,
) -> Output {
    let mut command = Command::new(binary);
    command
        .arg(mode)
        .arg(base_url)
        .arg(token_path)
        .arg(flag_path)
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy");
    match proxy {
        Some(addr) => {
            command
                .env("HTTP_PROXY", format!("http://{addr}"))
                .env("http_proxy", format!("http://{addr}"))
                .env("NO_PROXY", "")
                .env("no_proxy", "");
        }
        None => {
            command
                .env("NO_PROXY", "127.0.0.1")
                .env("no_proxy", "127.0.0.1");
        }
    }
    command.output().expect("spawn generated refresh consumer")
}

#[test]
fn generated_rust_client_refresh_on_401() {
    let root = temp_dir("rust-refresh");
    let source = root.join("src");
    let token_path = root.join("token");
    let flag_path = root.join("flag");
    let target = TargetProfile::Rust(RustTarget::Rust2021);
    let auth = FileBearerAuth::new(&token_path, ".svc.cluster.local", [FileBearerScheme::Http])
        .expect("valid file bearer contract");
    let generated = generate_for_target_with_file_bearer_auth(SPEC, &opts(target), target, &auth)
        .expect("generate Rust refresh client");
    materialize(&generated, &source);
    fs::rename(source.join("mod.rs"), source.join("lib.rs")).expect("install Rust lib root");
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "generated_refresh"
version = "0.0.0"
edition = "2021"

[dependencies]
reqwest = { version = "0.12", features = ["blocking", "json"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tokio = { version = "1", features = ["rt", "time"] }
"#,
    )
    .expect("write generated Rust manifest");
    crate::workspace_lock::pin_generated_dependency_lock(&root);
    fs::write(source.join("main.rs"), REFRESH_CONSUMER).expect("write generated Rust consumer");
    let build = Command::new("cargo")
        .arg("build")
        .arg("--quiet")
        .arg("--offline")
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .output()
        .expect("spawn cargo build for generated refresh client");
    assert_success(&build, "compile generated Rust refresh client");
    let binary = root.join("target/debug/generated_refresh");

    for case in refresh_cases() {
        let hook: Box<dyn Fn() + Send> = match case.hook {
            Hook::Nothing => Box::new(|| {}),
            Hook::WriteNewToken => {
                let token = token_path.clone();
                Box::new(move || fs::write(&token, "new\n").expect("write new token"))
            }
            Hook::CreateFlag => {
                let flag = flag_path.clone();
                Box::new(move || fs::write(&flag, "").expect("create clock flag"))
            }
        };
        let (addr, count, log) = auth_script_server(case.replies, case.delays_ms, hook);
        let (base_url, proxy) = if case.eligible {
            (ELIGIBLE_BASE.to_string(), Some(addr))
        } else {
            (format!("http://{addr}"), None)
        };
        let started = std::time::Instant::now();
        let out = run_refresh(
            &binary,
            case.mode,
            &base_url,
            &token_path,
            &flag_path,
            proxy,
        );
        let elapsed = started.elapsed();
        assert_success(&out, case.mode);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            case.expected_stdout,
            "{}",
            case.mode
        );
        assert_eq!(
            count.load(Ordering::SeqCst),
            case.expected_count,
            "{} request count",
            case.mode
        );
        let values = log.lock().expect("lock auth log").clone();
        let expected: Vec<Option<String>> = case
            .expected_values
            .iter()
            .map(|value| value.map(str::to_string))
            .collect();
        assert_eq!(values, expected, "{} Authorization values", case.mode);
        if case.mode == "deadline_second" {
            // The re-send gets the time left (about 300 ms), not a new 400 ms deadline.
            assert!(
                elapsed < std::time::Duration::from_millis(1200),
                "deadline_second took {elapsed:?}"
            );
        }
    }

    let _ = fs::remove_dir_all(&root);
}

/// A consumer for the default idempotency key. It prints the outcome of one mode.
const KEY_CONSUMER: &str = r#"use std::time::Duration;

use generated_retry::client::{CallOptions, Client, ClientError, RetryPolicy, TransportPolicy};

fn retrying() -> TransportPolicy {
    TransportPolicy {
        retry: Some(RetryPolicy { max_attempts: 3, delay: |_| Duration::from_millis(1), ..RetryPolicy::default() }),
        ..TransportPolicy::default()
    }
}

fn line<T>(result: Result<T, ClientError>, ok: impl Fn(&T) -> String) -> String {
    match result {
        Ok(value) => ok(&value),
        Err(err) => format!("err {err}|{err:?}"),
    }
}

macro_rules! show {
    ($call:expr) => {
        line($call, |p| format!("ok {}", p.ok))
    };
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("mode");
    let base_url = args.next().expect("base url");
    let client = Client::with_policy(base_url, retrying());
    let text = match mode.as_str() {
        "default" => show!(client.keyed(None)),
        "two_calls" => {
            let first = show!(client.keyed(None));
            let second = show!(client.keyed(None));
            format!("{first} {second}")
        }
        "option" => show!(client.keyed_with(None, CallOptions { idempotency_key: Some("k2".to_string()), ..Default::default() })),
        "header_wins" => show!(client.keyed_with(Some("k1".to_string()), CallOptions { idempotency_key: Some("k2".to_string()), ..Default::default() })),
        "empty_key" => show!(client.keyed(Some(String::new()))),
        "other_classes" => {
            let safe = show!(client.safe_read());
            let never = show!(client.never_retry());
            let plain = show!(client.plain());
            format!("{safe} {never} {plain}")
        }
        other => panic!("unknown mode {other}"),
    };
    println!("{text}");
}
"#;

/// The request line and every value of the `idempotency-key` header of one request.
type KeyLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;

/// Records each request. The first `fail_first` requests get a 503; the rest get `{"ok":true}`.
fn key_server(fail_first: usize) -> (SocketAddr, KeyLog) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind key server");
    let addr = listener.local_addr().expect("key server address");
    let log: KeyLog = Arc::new(Mutex::new(Vec::new()));
    let for_thread = Arc::clone(&log);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accept key request");
            let head = read_head_text(&mut stream);
            let request_line = head.lines().next().unwrap_or("").to_string();
            let values: Vec<String> = head
                .lines()
                .filter_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("idempotency-key")
                            .then(|| value.trim().to_string())
                    })
                })
                .collect();
            let seen = {
                let mut log = for_thread.lock().expect("lock key log");
                log.push((request_line, values));
                log.len() - 1
            };
            let reply = if seen < fail_first {
                FAIL_REPLY
            } else {
                FAST_REPLY
            };
            let _ = stream.write_all(reply);
        }
    });
    (addr, log)
}

/// Panics unless every request holds exactly one non-empty key and all keys are equal.
fn assert_stable_key(log: &[(String, Vec<String>)]) {
    assert!(!log.is_empty(), "no request was logged");
    let first = log[0].1.first().cloned().unwrap_or_default();
    for (line, values) in log {
        assert_eq!(
            values.len(),
            1,
            "{line}: one key header expected, got {values:?}"
        );
        assert!(!values[0].is_empty(), "{line}: the key is empty");
        assert_eq!(values[0], first, "{line}: the key changed between attempts");
    }
}

/// Generates the Rust client, builds `KEY_CONSUMER` against it and returns the
/// temp root and the consumer binary. With `mutate`, each retry sends a new key
/// (the negative control).
fn build_key_client(label: &str, mutate: bool) -> (PathBuf, PathBuf) {
    let root = temp_dir(label);
    let source = root.join("src");
    let target = TargetProfile::Rust(RustTarget::Rust2021);
    let generated =
        generate_for_target(SPEC, &opts(target), target).expect("generate Rust key client");
    materialize(&generated, &source);
    fs::rename(source.join("mod.rs"), source.join("lib.rs")).expect("install Rust lib root");
    if mutate {
        let path = source.join("client.rs");
        let before = fs::read_to_string(&path).expect("read generated client");
        let retry_line = "                req = next;\n";
        assert_eq!(
            before.matches(retry_line).count(),
            1,
            "retry line of send_with_retry"
        );
        let after = before.replace(
            retry_line,
            "                req = next.headers({ let mut fresh = reqwest::header::HeaderMap::new(); fresh.insert(\"idempotency-key\", reqwest::header::HeaderValue::from_str(&format!(\"{:032x}\", clock.random().to_bits())).expect(\"hex key\")); fresh });\n",
        );
        assert_ne!(before, after, "the mutation changed the client");
        fs::write(&path, after).expect("write mutated generated client");
    }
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
tokio = { version = "1", features = ["rt", "time"] }
"#,
    )
    .expect("write generated Rust manifest");
    crate::workspace_lock::pin_generated_dependency_lock(&root);
    fs::write(source.join("main.rs"), KEY_CONSUMER).expect("write generated Rust consumer");
    let build = Command::new("cargo")
        .arg("build")
        .arg("--quiet")
        .arg("--offline")
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .output()
        .expect("spawn cargo build for generated key client");
    assert_success(&build, "compile generated Rust key client");
    let binary = root.join("target/debug/generated_retry");
    (root, binary)
}

fn is_hex_key(value: &str) -> bool {
    value.len() == 32 && value.chars().all(|c| c.is_ascii_hexdigit())
}

#[test]
fn generated_rust_client_default_idempotency_key() {
    let (root, binary) = build_key_client("rust-key", false);

    // (mode, fail_first, expected stdout, expected requests)
    let cases: [(&str, usize, &str, usize); 6] = [
        ("default", 2, "ok true", 3),
        ("two_calls", 0, "ok true ok true", 2),
        ("option", 1, "ok true", 2),
        ("header_wins", 1, "ok true", 2),
        ("empty_key", 0, "ok true", 1),
        ("other_classes", 0, "ok true ok true ok true", 3),
    ];
    for (mode, fail_first, stdout, expected) in cases {
        let (addr, log) = key_server(fail_first);
        let out = run(&binary, mode, addr);
        assert_success(&out, mode);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            stdout,
            "{mode}"
        );
        let log = log.lock().expect("lock key log").clone();
        assert_eq!(log.len(), expected, "{mode} request count");
        match mode {
            // a, b: one key on the first attempt, the same key on each retry.
            "default" => {
                assert_stable_key(&log);
                assert!(is_hex_key(&log[0].1[0]), "{mode} key: {:?}", log[0].1);
            }
            // c: a new call gets a new key.
            "two_calls" => {
                for (line, values) in &log {
                    assert_eq!(values.len(), 1, "{line}: {values:?}");
                    assert!(is_hex_key(&values[0]), "{line}: {values:?}");
                }
                assert_ne!(log[0].1[0], log[1].1[0], "a new call gets a new key");
            }
            // d: the caller key of the option, and the declared header, win over the default.
            "option" => {
                for (line, values) in &log {
                    assert_eq!(values, &vec!["k2".to_string()], "{line}");
                }
            }
            "header_wins" => {
                for (line, values) in &log {
                    assert_eq!(values, &vec!["k1".to_string()], "{line}");
                }
            }
            // d: any value, even empty, counts as a key, so no default key is made.
            "empty_key" => assert_eq!(log[0].1, vec![String::new()]),
            // e: safe-read and plain calls send no key.
            "other_classes" => {
                let lines: Vec<&str> = log.iter().map(|(line, _)| line.as_str()).collect();
                assert!(
                    lines[0].contains("/safe")
                        && lines[1].contains("/never")
                        && lines[2].contains("/plain"),
                    "{lines:?}"
                );
                for (line, values) in &log {
                    assert!(values.is_empty(), "{line}: {values:?}");
                }
            }
            other => unreachable!("unknown mode {other}"),
        }
    }

    // f: a failed call keeps the key out of its text.
    let (addr, log) = key_server(3);
    let out = run(&binary, "default", addr);
    assert_success(&out, "default, failing");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.trim().starts_with("err"), "{stdout}");
    let log = log.lock().expect("lock key log").clone();
    assert_eq!(log.len(), 3, "failing call request count");
    let key = log[0].1[0].clone();
    assert!(
        !stdout.contains(&key),
        "the error text holds the key: {stdout}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn generated_rust_client_fresh_key_per_attempt_fails_the_stable_key_check() {
    let (root, binary) = build_key_client("rust-key-fresh", true);
    let (addr, log) = key_server(2);
    let out = run(&binary, "default", addr);
    assert_success(&out, "default with a fresh key per attempt");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok true");
    let copy = log.lock().expect("lock key log").clone();
    assert_eq!(copy.len(), 3, "fresh key request count");
    assert!(
        std::panic::catch_unwind(move || assert_stable_key(&copy)).is_err(),
        "the stable-key check must fail for a new key on each attempt"
    );
    let _ = fs::remove_dir_all(&root);
}
