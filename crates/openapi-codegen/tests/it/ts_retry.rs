use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use openapi_codegen::{
    generate, generate_with_auth, generate_with_file_bearer_auth, FileBearerAuth, FileBearerScheme,
    GenOptions, GenerationAuth, HttpClient, Lang, ManagedAuth, MANAGED_TOKEN_PATH,
};

const SPEC: &str = r##"{
  "openapi": "3.1.0",
  "info": { "title": "Retry contract", "version": "1.0.0" },
  "paths": {
    "/read": {
      "get": {
        "operationId": "readThing",
        "x-retry-class": "safe-read",
        "responses": { "200": { "description": "ok", "content": { "application/json": { "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } } } } } }
      }
    },
    "/write": {
      "post": {
        "operationId": "writeThing",
        "x-retry-class": "idempotency-key",
        "responses": { "200": { "description": "ok", "content": { "application/json": { "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } } } } } }
      }
    },
    "/mutate": {
      "delete": {
        "operationId": "mutateThing",
        "x-retry-class": "non-retryable",
        "responses": { "200": { "description": "ok", "content": { "application/json": { "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } } } } } }
      }
    },
    "/plain": {
      "get": {
        "operationId": "plainThing",
        "responses": { "200": { "description": "ok", "content": { "application/json": { "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } } } } } }
      }
    }
  }
}"##;

/// `__EXTRA__` is `axios: fakeAxios,` for the axios backend and empty for fetch.
const CONTRACT: &str = r##"import { createClient } from "./generated/client.ts";
import { DeadlineExceededError } from "./generated/runtime.ts";

const hang = setTimeout(() => {
  console.error("hang");
  process.exit(2);
}, 20000);
hang.unref();

const fakeAxios: any = {
  request: async (cfg: any) => {
    const r = await fetch(cfg.baseURL + cfg.url, { method: cfg.method, signal: cfg.signal });
    if (!r.ok) throw Object.assign(new Error(`HTTP ${r.status}`), { response: { status: r.status } });
    return { data: await r.json() };
  },
};

const ports = process.argv.slice(2);
const retry = { maxAttempts: 3, delayMs: () => 5 };
const client = (i: number, extra: any = {}): any =>
  createClient({ baseUrl: `http://127.0.0.1:${ports[i]}`, __EXTRA__ retry, ...extra });

async function failure(call: () => Promise<unknown>): Promise<unknown> {
  try {
    await call();
  } catch (error) {
    return error;
  }
  throw new Error("expected the call to fail");
}

const same = (a: unknown, b: unknown, what: string) => {
  if (JSON.stringify(a) !== JSON.stringify(b)) throw new Error(`${what}: got ${JSON.stringify(a)}`);
};

// (a) a safe-read call succeeds on the third attempt.
same(await client(0).readThing(), { ok: true }, "a");

// (b) a safe-read call stops at maxAttempts and rejects with the 503.
const b = await failure(() => client(1).readThing());
if (!String((b as any).message).includes("503")) throw new Error(`b: got ${String(b)}`);

// (c) non-retryable is sent once.
await failure(() => client(2).mutateThing());

// (d) an unclassified operation is sent once.
await failure(() => client(3).plainThing());

// (e) idempotency-key without a caller key gets a default key and is retried (3 requests).
await failure(() => client(4).writeThing());

// (e2) idempotency-key with a key is retried and succeeds on the third attempt.
same(await client(5, { headers: { "Idempotency-Key": "k1" } }).writeThing(), { ok: true }, "e2");

// (f) with no retry policy a safe-read call is sent once.
await failure(() => client(6, { retry: undefined }).readThing());

// (g) a 404 is not retried.
await failure(() => client(7).readThing());

// (h) a deadline is not retried.
const h = await failure(() => client(8).readThing({ timeoutMs: 300 }));
if (!(h instanceof DeadlineExceededError)) throw new Error(`h: got ${String(h)}`);

console.log("ok");
"##;

fn opts(http_client: HttpClient) -> GenOptions {
    GenOptions::new(Lang::Ts, PathBuf::new(), PathBuf::new(), "createClient")
        .with_emit_hooks(false)
        .with_http_client(http_client)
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

/// Reads one request head, byte by byte, up to the blank line. False when the
/// client closes first.
fn read_request_head(stream: &mut TcpStream) -> bool {
    let mut seen = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(1) => {
                seen.push(byte[0]);
                if seen.ends_with(b"\r\n\r\n") {
                    return true;
                }
            }
            _ => return false,
        }
    }
}

/// Counts every connection that sends a request, and never answers it. Each
/// socket stays open, so only the client can end the call.
fn slow_server(count: Arc<AtomicUsize>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow server");
    let port = listener.local_addr().expect("slow server address").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let count = Arc::clone(&count);
            thread::spawn(move || {
                if read_request_head(&mut stream) {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                std::mem::forget(stream);
            });
        }
    });
    port
}

/// Counts every request. The first `fail_first` requests get `status`; later
/// ones get `{"ok":true}`. Each response closes its connection.
fn status_server(count: Arc<AtomicUsize>, fail_first: usize, status: u16) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind status server");
    let port = listener.local_addr().expect("status server address").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let count = Arc::clone(&count);
            thread::spawn(move || {
                if read_request_head(&mut stream) {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let reply: Vec<u8> = if n >= fail_first {
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}".to_vec()
                    } else {
                        format!(
                            "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .into_bytes()
                    };
                    let _ = stream.write_all(&reply);
                }
            });
        }
    });
    port
}

/// Two rewrites, made only in this test's copy of the output, so Node can run
/// it. Node's ESM loader needs the `.ts` extension on a relative import. Node's
/// strip-only mode cannot run a parameter property, which the plain runtime keeps
/// for `tsc`; the managed and file-bearer runtimes make the same constructor
/// rewrite in `runtime.rs`. The generated code this test checks is unchanged.
fn make_node_runnable(dir: &Path) {
    for name in ["client.ts", "runtime.ts"] {
        let path = dir.join(name);
        let text = fs::read_to_string(&path).expect("read generated TypeScript");
        let text = text
            .replace("from \"./runtime\"", "from \"./runtime.ts\"")
            .replace("from \"./types\"", "from \"./types.ts\"")
            .replacen(
                "  constructor(private readonly maxInFlight: number) {}",
                "  private readonly maxInFlight: number;\n  constructor(maxInFlight: number) { this.maxInFlight = maxInFlight; }",
                1,
            );
        fs::write(&path, text).expect("write Node-runnable TypeScript");
    }
}

fn node_is_installed() -> bool {
    Command::new("node").arg("--version").output().is_ok()
}

fn run_contract(label: &str, http_client: HttpClient, axios_stub: bool) {
    let root = temp_dir(label);
    let generated_dir = root.join("generated");
    let output = generate(SPEC, &opts(http_client)).expect("generate TypeScript client");
    output
        .write_to_dir(&generated_dir)
        .expect("write generated output");
    make_node_runnable(&generated_dir);
    if axios_stub {
        // axios is not installed here: a stub package stands in for it. The
        // script passes its own instance, so the stub's `create` is never used.
        let package = root.join("node_modules/axios");
        fs::create_dir_all(&package).expect("create axios stub directory");
        fs::write(
            package.join("package.json"),
            r#"{"name":"axios","type":"module","main":"index.js"}"#,
        )
        .expect("write axios stub manifest");
        fs::write(
            package.join("index.js"),
            r#"export default { create() { throw new Error("stub axios: pass config.axios"); } };
"#,
        )
        .expect("write axios stub");
    }

    // Nine servers, in the order the script reads its ports.
    let counts: Vec<Arc<AtomicUsize>> = (0..9).map(|_| Arc::new(AtomicUsize::new(0))).collect();
    let plan: [(usize, u16); 8] = [
        (2, 503),    // 0: safe-read, succeeds on the third attempt
        (1000, 503), // 1: safe-read, always 503
        (1000, 503), // 2: non-retryable
        (1000, 503), // 3: unclassified
        (1000, 503), // 4: idempotency-key without a caller key
        (2, 503),    // 5: idempotency-key with a key, succeeds on the third attempt
        (1000, 503), // 6: no retry policy
        (1000, 404), // 7: safe-read, 404 is not retried
    ];
    let mut ports: Vec<u16> = plan
        .iter()
        .zip(&counts)
        .map(|(&(fail_first, status), count)| status_server(Arc::clone(count), fail_first, status))
        .collect();
    ports.push(slow_server(Arc::clone(&counts[8])));

    let extra = if axios_stub { "axios: fakeAxios," } else { "" };
    let script_path = root.join("contract.ts");
    fs::write(&script_path, CONTRACT.replace("__EXTRA__", extra)).expect("write contract script");
    let mut command = Command::new("node");
    command
        .arg("--experimental-strip-types")
        .arg("--no-warnings")
        .arg(&script_path);
    for port in &ports {
        command.arg(port.to_string());
    }
    let run = command.output().expect("spawn node");
    assert!(
        run.status.success(),
        "{label} retry contract failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim_end(), "ok");
    let seen: Vec<usize> = counts.iter().map(|c| c.load(Ordering::SeqCst)).collect();
    assert_eq!(
        seen,
        vec![3, 3, 1, 1, 3, 3, 1, 1, 1],
        "{label}: requests per server (safe-read 0/1/6/7, non-retryable 2, unclassified 3, idempotency-key 4/5, deadline 8)"
    );
    fs::remove_dir_all(root).expect("remove retry temp directory");
}

#[test]
fn fetch_backend_retry() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    run_contract("fetch", HttpClient::Fetch, false);
}

#[test]
fn axios_backend_retry() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    run_contract("axios", HttpClient::Axios, true);
}

/// Answers request `n` with `replies[n]` when it exists: the status, and the
/// `Retry-After` header when given. Later requests get `{"ok":true}`. Each
/// response closes its connection.
fn scripted_server(count: Arc<AtomicUsize>, replies: Vec<(u16, Option<String>)>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind scripted server");
    let port = listener
        .local_addr()
        .expect("scripted server address")
        .port();
    let replies = Arc::new(replies);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let count = Arc::clone(&count);
            let replies = Arc::clone(&replies);
            thread::spawn(move || {
                if read_request_head(&mut stream) {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let reply: Vec<u8> = match replies.get(n) {
                        Some((status, retry_after)) => {
                            let header = retry_after
                                .as_ref()
                                .map(|value| format!("Retry-After: {value}\r\n"))
                                .unwrap_or_default();
                            format!(
                                "HTTP/1.1 {status} X\r\n{header}Content-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                            .into_bytes()
                        }
                        None => b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}".to_vec(),
                    };
                    let _ = stream.write_all(&reply);
                }
            });
        }
    });
    port
}

/// One server per case, in the order the script reads its ports. The script
/// sets `now` to 1994-11-06 08:49:37 GMT, the clock of the HTTP-date cases.
const RETRY_AFTER_CONTRACT: &str = r##"import { createClient } from "./generated/client.ts";
import { CancelledError, DeadlineExceededError } from "./generated/runtime.ts";

const hang = setTimeout(() => {
  console.error("hang");
  process.exit(2);
}, 20000);
hang.unref();

const fakeAxios: any = {
  request: async (cfg: any) => {
    const r = await fetch(cfg.baseURL + cfg.url, { method: cfg.method, signal: cfg.signal });
    if (!r.ok) {
      throw Object.assign(new Error(`HTTP ${r.status}`), {
        response: { status: r.status, headers: Object.fromEntries(r.headers) },
      });
    }
    return { data: await r.json() };
  },
};

const ports = process.argv.slice(2);
const FIXED_NOW = Date.UTC(1994, 10, 6, 8, 49, 37);
const policy = (sleeps: number[], over: any = {}): any => ({
  maxAttempts: 3,
  jitter: 0,
  now: () => FIXED_NOW,
  sleep: async (ms: number) => {
    sleeps.push(ms);
  },
  ...over,
});
const client = (i: number, retry: any, extra: any = {}): any =>
  createClient({ baseUrl: `http://127.0.0.1:${ports[i]}`, __EXTRA__ retry, ...extra });
const seq = (values: number[]): (() => number) => {
  let k = 0;
  return () => values[k++];
};

async function failure(call: () => Promise<unknown>): Promise<any> {
  try {
    await call();
  } catch (error) {
    return error;
  }
  throw new Error("expected the call to fail");
}

const same = (a: unknown, b: unknown, what: string) => {
  if (JSON.stringify(a) !== JSON.stringify(b)) throw new Error(`${what}: got ${JSON.stringify(a)}`);
};

// 0: Retry-After in seconds.
{
  const s: number[] = [];
  same(await client(0, policy(s)).readThing(), { ok: true }, "0");
  same(s, [2000], "0 sleeps");
}
// 1: Retry-After as an HTTP date, 3 s after `now`.
{
  const s: number[] = [];
  same(await client(1, policy(s)).readThing(), { ok: true }, "1");
  same(s, [3000], "1 sleeps");
}
// 2: 503 without Retry-After uses baseDelayMs.
{
  const s: number[] = [];
  same(await client(2, policy(s, { baseDelayMs: 100 })).readThing(), { ok: true }, "2");
  same(s, [100], "2 sleeps");
}
// 3: a server value above the cap is capped.
{
  const s: number[] = [];
  same(await client(3, policy(s, { maxDelayMs: 5000 })).readThing(), { ok: true }, "3");
  same(s, [5000], "3 sleeps");
}
// 4: exponential delay, capped; the third attempt fails the call.
{
  const s: number[] = [];
  const e = await failure(() => client(4, policy(s, { baseDelayMs: 100, maxDelayMs: 250 })).readThing());
  if (!String(e.message).includes("500")) throw new Error(`4: got ${String(e)}`);
  same(s, [100, 200], "4 sleeps");
}
// 5: jitter bounds, with random at 0 and at 0.999.
{
  const s: number[] = [];
  same(
    await client(5, policy(s, { baseDelayMs: 1000, jitter: 0.2, random: seq([0, 0.999]) })).readThing(),
    { ok: true },
    "5",
  );
  if (s.length !== 2 || s[0] !== 800) throw new Error(`5: got ${JSON.stringify(s)}`);
  if (Math.abs(s[1] - 2000 * (0.8 + 0.2 * 0.999)) >= 0.001) throw new Error(`5 second: got ${s[1]}`);
}
// 6: the deadline is reached before the wait ends; no sleep, no second request.
{
  const s: number[] = [];
  const e = await failure(() => client(6, policy(s)).readThing({ timeoutMs: 1000 }));
  if (!(e instanceof DeadlineExceededError)) throw new Error(`6: got ${String(e)}`);
  same(s, [], "6 sleeps");
}
// 7: abort during the wait; no second request.
{
  const s: number[] = [];
  const ac = new AbortController();
  const e = await failure(() =>
    client(
      7,
      policy(s, {
        sleep: async (ms: number) => {
          s.push(ms);
          ac.abort();
        },
      }),
    ).readThing({ signal: ac.signal }),
  );
  if (!(e instanceof CancelledError)) throw new Error(`7: got ${String(e)}`);
  same(s, [100], "7 sleeps");
}
// 8: 401 is not retried.
{
  const s: number[] = [];
  const e = await failure(() => client(8, policy(s)).readThing());
  if (!String(e.message).includes("401")) throw new Error(`8: got ${String(e)}`);
  same(s, [], "8 sleeps");
}
// 9: 404 is not retried.
{
  const s: number[] = [];
  await failure(() => client(9, policy(s)).readThing());
  same(s, [], "9 sleeps");
}
// 10: a Retry-After that is not a number or a date is ignored.
{
  const s: number[] = [];
  same(await client(10, policy(s, { baseDelayMs: 100 })).readThing(), { ok: true }, "10");
  same(s, [100], "10 sleeps");
}
// 11: a negative Retry-After is ignored.
{
  const s: number[] = [];
  same(await client(11, policy(s, { baseDelayMs: 100 })).readThing(), { ok: true }, "11");
  same(s, [100], "11 sleeps");
}

console.log("ok");
"##;

fn run_retry_after_contract(label: &str, http_client: HttpClient, axios_stub: bool) {
    let root = temp_dir(label);
    let generated_dir = root.join("generated");
    let output = generate(SPEC, &opts(http_client)).expect("generate TypeScript client");
    output
        .write_to_dir(&generated_dir)
        .expect("write generated output");
    make_node_runnable(&generated_dir);
    if axios_stub {
        let package = root.join("node_modules/axios");
        fs::create_dir_all(&package).expect("create axios stub directory");
        fs::write(
            package.join("package.json"),
            r#"{"name":"axios","type":"module","main":"index.js"}"#,
        )
        .expect("write axios stub manifest");
        fs::write(
            package.join("index.js"),
            r#"export default { create() { throw new Error("stub axios: pass config.axios"); } };
"#,
        )
        .expect("write axios stub");
    }

    // The replies of each case, in the order of the table in the spec.
    let cases: Vec<Vec<(u16, Option<String>)>> = vec![
        vec![(429, Some("2".into()))],
        vec![(429, Some("Sun, 06 Nov 1994 08:49:40 GMT".into()))],
        vec![(503, None)],
        vec![(429, Some("3600".into()))],
        vec![(500, None), (500, None), (500, None)],
        vec![(503, None), (503, None)],
        vec![(503, Some("30".into()))],
        vec![(503, None)],
        vec![(401, None)],
        vec![(404, None)],
        vec![(503, Some("soon".into()))],
        vec![(429, Some("-1".into()))],
    ];
    let counts: Vec<Arc<AtomicUsize>> = cases
        .iter()
        .map(|_| Arc::new(AtomicUsize::new(0)))
        .collect();
    let ports: Vec<u16> = cases
        .iter()
        .zip(&counts)
        .map(|(replies, count)| scripted_server(Arc::clone(count), replies.clone()))
        .collect();

    let extra = if axios_stub { "axios: fakeAxios," } else { "" };
    let script_path = root.join("contract.ts");
    fs::write(
        &script_path,
        RETRY_AFTER_CONTRACT.replace("__EXTRA__", extra),
    )
    .expect("write retry-after contract script");
    let mut command = Command::new("node");
    command
        .arg("--experimental-strip-types")
        .arg("--no-warnings")
        .arg(&script_path);
    for port in &ports {
        command.arg(port.to_string());
    }
    let run = command.output().expect("spawn node");
    assert!(
        run.status.success(),
        "{label} retry-after contract failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim_end(), "ok");
    let seen: Vec<usize> = counts.iter().map(|c| c.load(Ordering::SeqCst)).collect();
    assert_eq!(
        seen,
        vec![2, 2, 2, 2, 3, 3, 1, 1, 1, 1, 2, 2],
        "{label}: requests per case (0-3 one retry, 4 and 5 full retries, 6 and 7 stop at once, 8 and 9 not retried, 10 and 11 retried)"
    );
    fs::remove_dir_all(root).expect("remove retry-after temp directory");
}

#[test]
fn fetch_backend_retry_after() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    run_retry_after_contract("fetch-after", HttpClient::Fetch, false);
}

#[test]
fn axios_backend_retry_after() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    run_retry_after_contract("axios-after", HttpClient::Axios, true);
}

/// One 401 re-send with a fresh token (issue #693). `__TRANSPORT__` is `fetch`
/// or `axios`; `__MODE__` is `file-bearer`, `managed` or `plain`. The Node
/// script records the `Authorization` value of every call it sends.
const REFRESH_CONTRACT: &str = r##"import { request, DeadlineExceededError } from "./generated/runtime.ts";
import { writeFile } from "node:fs/promises";

const [tokenPath, baseUrl] = process.argv.slice(2);
const transportKind = "__TRANSPORT__";
const mode = "__MODE__";

const hang = setTimeout(() => {
  console.error("hang");
  process.exit(2);
}, 20000);
hang.unref();

// `plan[n]` is the status of call n; the last status repeats.
const state = { plan: [401], calls: [], keys: [], hangFirst: false, beforeAnswer: null };

async function answer(headers, signal) {
  const n = state.calls.length;
  state.calls.push(headers.Authorization ?? null);
  state.keys.push(headers["Idempotency-Key"] ?? null);
  if (state.beforeAnswer) await state.beforeAnswer(n);
  if (state.hangFirst && n === 0) {
    await new Promise((_, reject) => signal.addEventListener("abort", () => reject(new Error("aborted"))));
  }
  return state.plan[Math.min(n, state.plan.length - 1)];
}

const fakeFetch = async (_url, init) => {
  const status = await answer(init.headers, init.signal);
  return { ok: status < 400, status, headers: new Headers(), async json() { return { ok: true }; } };
};
const fakeAxios = async (cfg) => {
  const status = await answer(cfg.headers, cfg.signal);
  if (status >= 400) throw Object.assign(new Error(`HTTP ${status}`), { response: { status } });
  return { data: { ok: true } };
};
const transport = transportKind === "fetch" ? { fetch: fakeFetch } : { axios: { request: fakeAxios } };

const readArgs = { method: "GET", path: "/read", retryClass: "safe-read" };
const retryPolicy = (now) => ({ maxAttempts: 3, sleep: async () => {}, delayMs: () => 0, now });
const fresh = (extra = {}) => ({ baseUrl, ...transport, ...extra });
const statusOf = (error) => error?.status ?? error?.response?.status;

function reset(plan, options = {}) {
  state.plan = plan;
  state.calls = [];
  state.keys = [];
  state.hangFirst = false;
  state.beforeAnswer = null;
  Object.assign(state, options);
}

async function outcome(promise) {
  try {
    return { value: await promise };
  } catch (error) {
    return { error };
  }
}

function check(label, condition, detail) {
  if (!condition) throw new Error(`${label}: ${detail}`);
}

// The token is read before a call is sent. Rewrite it while call 0 is in
// flight, so the re-send reads the new token and call 0 keeps the old one.
const rotateOnFirstCall = async (n) => {
  if (n === 0) await writeFile(tokenPath, "new\n");
};

async function refreshCases() {
  // 1. 401 then 200: the re-send carries the new token. Twice: without and with config.retry.
  for (const retry of [undefined, retryPolicy()]) {
    await writeFile(tokenPath, "old\n");
    reset([401, 200], { beforeAnswer: rotateOnFirstCall });
    const { value, error } = await outcome(request(fresh({ retry }), readArgs));
    check("1", error === undefined, String(error));
    check("1", JSON.stringify(value) === '{"ok":true}', JSON.stringify(value));
    check("1", JSON.stringify(state.calls) === '["Bearer old","Bearer new"]', JSON.stringify(state.calls));
  }

  // 2. 401 then 401: the second 401 is returned, and exactly two calls arrive. Twice: without and with config.retry.
  for (const retry of [undefined, retryPolicy()]) {
    await writeFile(tokenPath, "old\n");
    reset([401, 401]);
    const { error } = await outcome(request(fresh({ retry }), readArgs));
    check("2", error !== undefined && statusOf(error) === 401, String(error));
    check("2", state.calls.length === 2, JSON.stringify(state.calls));
  }

  // 3. A write re-sends with a default or a caller Idempotency-Key.
  const writeArgs = { method: "POST", path: "/write", retryClass: "idempotency-key" };
  await writeFile(tokenPath, "old\n");
  reset([401, 200], { beforeAnswer: rotateOnFirstCall });
  const noKey = await outcome(request(fresh({ retry: retryPolicy() }), writeArgs));
  check("3a", noKey.error === undefined, String(noKey.error));
  check("3a", JSON.stringify(state.calls) === '["Bearer old","Bearer new"]', JSON.stringify(state.calls));
  // Rule b: the 401 re-send carries the same Idempotency-Key as the first send.
  const uuid = /^[0-9a-f-]{36}$/;
  check("3a", state.keys.length === 2 && typeof state.keys[0] === "string" && uuid.test(state.keys[0]), JSON.stringify(state.keys));
  check("3a", state.keys[1] === state.keys[0], JSON.stringify(state.keys));
  for (const args of [
    { method: "DELETE", path: "/mutate", retryClass: "non-retryable" },
    { method: "GET", path: "/plain" },
  ]) {
    await writeFile(tokenPath, "old\n");
    reset([401, 200], { beforeAnswer: rotateOnFirstCall });
    const other = await outcome(request(fresh({ retry: retryPolicy() }), args));
    check("3b", other.error !== undefined && statusOf(other.error) === 401, `${args.path}: ${other.error}`);
    check("3b", state.calls.length === 1, `${args.path}: ${JSON.stringify(state.calls)}`);
  }
  await writeFile(tokenPath, "old\n");
  reset([401, 200], { beforeAnswer: rotateOnFirstCall });
  const keyed = await outcome(request(fresh({ retry: retryPolicy(), headers: { "Idempotency-Key": "k1" } }), writeArgs));
  check("3c", keyed.error === undefined, String(keyed.error));
  check("3c", state.calls.length === 2, JSON.stringify(state.calls));

  // 4a. The deadline ends during the first request: DeadlineExceededError, one call.
  await writeFile(tokenPath, "old\n");
  reset([401, 200], { hangFirst: true });
  const hung = await outcome(request(fresh({ retry: retryPolicy() }), readArgs, { timeoutMs: 100 }));
  check("4a", hung.error instanceof DeadlineExceededError, String(hung.error));
  check("4a", state.calls.length === 1, JSON.stringify(state.calls));

  // 4b. The clock is past the deadline when the 401 arrives: no re-send, DeadlineExceededError, one call.
  let clock = 0;
  await writeFile(tokenPath, "old\n");
  reset([401, 200], {
    beforeAnswer: async (n) => {
      if (n === 0) clock = 1000;
    },
  });
  const late = await outcome(request(fresh({ retry: retryPolicy(() => clock) }), readArgs, { timeoutMs: 500 }));
  check("4b", late.error instanceof DeadlineExceededError, String(late.error));
  check("4b", state.calls.length === 1, JSON.stringify(state.calls));

  // 5. File bearer only: a caller Authorization header means no token source, so one call.
  if (mode === "file-bearer") {
    reset([401, 200]);
    const fixed = await outcome(
      request(fresh({ retry: retryPolicy(), headers: { Authorization: "Bearer fixed" } }), readArgs),
    );
    check("5", fixed.error !== undefined && statusOf(fixed.error) === 401, String(fixed.error));
    check("5", JSON.stringify(state.calls) === '["Bearer fixed"]', JSON.stringify(state.calls));
  }

  // 6. A 404 is not retried.
  await writeFile(tokenPath, "old\n");
  reset([404, 200]);
  const notFound = await outcome(request(fresh({ retry: retryPolicy() }), readArgs));
  check("6", notFound.error !== undefined && statusOf(notFound.error) === 404, String(notFound.error));
  check("6", state.calls.length === 1, JSON.stringify(state.calls));

  // 7. A 503 retry is unchanged: 503, 503, 200 is three calls.
  reset([503, 503, 200]);
  const retried = await outcome(request(fresh({ retry: retryPolicy() }), readArgs));
  check("7", JSON.stringify(retried.value) === '{"ok":true}', String(retried.error));
  check("7", state.calls.length === 3, JSON.stringify(state.calls));
}

async function plainCase() {
  // The plain runtime has no token source: a 401 gives exactly one call.
  reset([401, 200]);
  const { error } = await outcome(request(fresh({ retry: retryPolicy() }), readArgs));
  check("plain", error !== undefined && statusOf(error) === 401, String(error));
  check("plain", state.calls.length === 1, JSON.stringify(state.calls));
}

if (mode === "plain") {
  await plainCase();
} else {
  await refreshCases();
}

console.log("ok");
"##;

/// Writes an axios stub package beside the generated tree (Node finds it by
/// walking up from the runtime). The script always passes `config.axios`.
fn write_refresh_axios_stub(root: &Path) {
    let package = root.join("node_modules/axios");
    fs::create_dir_all(&package).expect("create axios stub directory");
    fs::write(
        package.join("package.json"),
        r#"{"name":"axios","type":"module","main":"index.js"}"#,
    )
    .expect("write axios stub manifest");
    fs::write(
        package.join("index.js"),
        r#"export default { create() { throw new Error("stub axios: pass config.axios"); } };
"#,
    )
    .expect("write axios stub");
}

fn run_refresh_script(label: &str, script: &Path, args: &[&str]) {
    let run = Command::new("node")
        .arg("--experimental-strip-types")
        .arg("--no-warnings")
        .arg(script)
        .args(args)
        .output()
        .expect("spawn node");
    assert!(
        run.status.success(),
        "{label} refresh contract failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim_end(), "ok");
}

#[derive(Clone, Copy)]
enum RefreshAuth {
    FileBearer,
    Managed,
}

fn run_refresh_contract(label: &str, http_client: HttpClient, transport: &str, auth: RefreshAuth) {
    let root = temp_dir(label);
    let generated_dir = root.join("generated");
    let token = root.join("token");
    fs::write(&token, "old\n").expect("write token file");
    let (output, base_url, mode) = match auth {
        RefreshAuth::FileBearer => {
            let file_bearer =
                FileBearerAuth::new(&token, ".svc.cluster.local", [FileBearerScheme::Http])
                    .expect("valid file bearer contract");
            let output = generate_with_file_bearer_auth(SPEC, &opts(http_client), &file_bearer)
                .expect("generate file-bearer TypeScript client");
            (
                output,
                "http://svc.apps.svc.cluster.local:7373",
                "file-bearer",
            )
        }
        RefreshAuth::Managed => {
            let ca = root.join("ca.crt");
            fs::write(&ca, "test-ca\n").expect("write CA file");
            let managed =
                ManagedAuth::new(&ca, [FileBearerScheme::Https]).expect("valid managed contract");
            let auth = GenerationAuth::new(None, Some(managed)).expect("valid auth selection");
            let output = generate_with_auth(SPEC, &opts(http_client), &auth)
                .expect("generate managed TypeScript client");
            (output, "https://svc.example.internal", "managed")
        }
    };
    output
        .write_to_dir(&generated_dir)
        .expect("write generated output");
    if matches!(auth, RefreshAuth::Managed) {
        // The managed token path is fixed in the output. Point this test's copy at the temp token.
        let runtime = generated_dir.join("runtime.ts");
        let text = fs::read_to_string(&runtime).expect("read managed runtime");
        let fixed = format!("\"{MANAGED_TOKEN_PATH}\"");
        assert!(
            text.contains(&fixed),
            "{label}: managed token path literal not found"
        );
        let text = text.replace(&fixed, &format!("\"{}\"", token.display()));
        fs::write(&runtime, text).expect("write managed runtime with temp token path");
    }
    make_node_runnable(&generated_dir);
    if transport == "axios" {
        write_refresh_axios_stub(&root);
    }
    let script = root.join("contract.ts");
    fs::write(
        &script,
        REFRESH_CONTRACT
            .replace("__TRANSPORT__", transport)
            .replace("__MODE__", mode),
    )
    .expect("write refresh contract script");
    run_refresh_script(
        label,
        &script,
        &[token.to_str().expect("UTF-8 temp path"), base_url],
    );

    if matches!(auth, RefreshAuth::Managed) {
        // A plain client (no auth) runs the same script: a 401 gives exactly one call.
        let plain_dir = root.join("plain");
        let plain_generated = plain_dir.join("generated");
        let plain = generate(SPEC, &opts(http_client)).expect("generate plain TypeScript client");
        plain
            .write_to_dir(&plain_generated)
            .expect("write plain generated output");
        make_node_runnable(&plain_generated);
        let plain_script = plain_dir.join("contract.ts");
        fs::write(
            &plain_script,
            REFRESH_CONTRACT
                .replace("__TRANSPORT__", transport)
                .replace("__MODE__", "plain"),
        )
        .expect("write plain contract script");
        run_refresh_script(
            &format!("{label}-plain"),
            &plain_script,
            &[
                token.to_str().expect("UTF-8 temp path"),
                "http://127.0.0.1:9",
            ],
        );
    }
    fs::remove_dir_all(root).expect("remove refresh temp directory");
}

#[test]
fn fetch_backend_refresh_on_401_file_bearer() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    run_refresh_contract(
        "fetch-file-bearer",
        HttpClient::Fetch,
        "fetch",
        RefreshAuth::FileBearer,
    );
}

#[test]
fn axios_backend_refresh_on_401_file_bearer() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    run_refresh_contract(
        "axios-file-bearer",
        HttpClient::Axios,
        "axios",
        RefreshAuth::FileBearer,
    );
}

#[test]
fn fetch_backend_refresh_on_401_managed() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    run_refresh_contract(
        "fetch-managed",
        HttpClient::Fetch,
        "fetch",
        RefreshAuth::Managed,
    );
}

#[test]
fn axios_backend_refresh_on_401_managed() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    run_refresh_contract(
        "axios-managed",
        HttpClient::Axios,
        "axios",
        RefreshAuth::Managed,
    );
}

/// The idempotency-key contract (rules a to f): the generated client adds one
/// default `Idempotency-Key` for each call of an `idempotency-key` operation.
const KEY_CONTRACT: &str = r##"import { request } from "./generated/runtime.ts";
import { inspect } from "node:util";

const transportKind = "__TRANSPORT__";
const baseUrl = "http://127.0.0.1:9";

const hang = setTimeout(() => {
  console.error("hang");
  process.exit(2);
}, 20000);
hang.unref();

// `plan[n]` is the status of request n of one call; the last status repeats.
const state = { plan: [200], seen: [] };

async function answer(headers) {
  const n = state.seen.length;
  state.seen.push({ ...headers });
  return state.plan[Math.min(n, state.plan.length - 1)];
}

function reset(plan) {
  state.plan = plan;
  state.seen = [];
}

const fakeFetch = async (_url, init) => {
  const status = await answer(init.headers);
  return { ok: status < 400, status, headers: new Headers(), async json() { return { ok: true }; } };
};
// The failure has the shape of a real AxiosError: the request config (with the
// headers) sits on the error, and toJSON puts the config into JSON.stringify.
const fakeAxios = async (cfg) => {
  const status = await answer(cfg.headers);
  if (status >= 400) {
    throw Object.assign(new Error(`HTTP ${status}`), {
      response: {
        status,
        headers: {},
        config: cfg,
        request: { _header: JSON.stringify(cfg.headers) },
      },
      config: cfg,
      request: { _header: JSON.stringify(cfg.headers) },
      toJSON() {
        return { message: this.message, config: this.config };
      },
    });
  }
  return { data: { ok: true } };
};
const transport = transportKind === "fetch" ? { fetch: fakeFetch } : { axios: { request: fakeAxios } };

const writeArgs = { method: "POST", path: "/write", retryClass: "idempotency-key" };
const retryPolicy = () => ({ maxAttempts: 3, sleep: async () => {}, delayMs: () => 0 });
const fresh = (extra = {}) => ({ baseUrl, ...transport, ...extra });
const statusOf = (error) => error?.status ?? error?.response?.status;
const UUID = /^[0-9a-f-]{36}$/;

async function outcome(promise) {
  try {
    return { value: await promise };
  } catch (error) {
    return { error };
  }
}

function check(label, condition, detail) {
  if (!condition) throw new Error(`${label}: ${detail}`);
}

// Every attempt of one call sends the same key, and the key is a UUID.
function assertStable(seen) {
  const first = seen[0]["Idempotency-Key"];
  check("ab", typeof first === "string" && UUID.test(first), JSON.stringify(seen));
  for (const headers of seen) {
    check("ab", headers["Idempotency-Key"] === first, JSON.stringify(seen));
  }
}

const hasKeyName = (headers) => Object.keys(headers).some((name) => name.toLowerCase() === "idempotency-key");

async function keyCases() {
  // a, b: one key before the first attempt, the same key in the retries.
  reset([503, 503, 200]);
  const first = await outcome(request(fresh({ retry: retryPolicy() }), writeArgs));
  check("a", first.error === undefined, String(first.error));
  check("a", state.seen.length === 3, JSON.stringify(state.seen));
  assertStable(state.seen);
  const firstKey = state.seen[0]["Idempotency-Key"];

  // c: a new call gets a new key.
  reset([200]);
  const second = await outcome(request(fresh(), writeArgs));
  check("c", second.error === undefined, String(second.error));
  check("c", state.seen.length === 1, JSON.stringify(state.seen));
  const secondKey = state.seen[0]["Idempotency-Key"];
  check("c", typeof secondKey === "string" && secondKey !== firstKey, `${firstKey} ${secondKey}`);

  // d: a caller key wins; the client adds none. The config name is in lower case.
  reset([503, 200]);
  const configKey = await outcome(request(fresh({ retry: retryPolicy(), headers: { "idempotency-key": "k1" } }), writeArgs));
  check("d", configKey.error === undefined, String(configKey.error));
  check("d", state.seen.length === 2, JSON.stringify(state.seen));
  for (const headers of state.seen) {
    check("d", headers["idempotency-key"] === "k1", JSON.stringify(state.seen));
    check("d", !("Idempotency-Key" in headers), JSON.stringify(state.seen));
  }

  // d: a per-call caller key wins too.
  reset([503, 200]);
  const callKey = await outcome(request(fresh({ retry: retryPolicy() }), { ...writeArgs, headers: { "Idempotency-Key": "k2" } }));
  check("d", callKey.error === undefined, String(callKey.error));
  check("d", state.seen.length === 2, JSON.stringify(state.seen));
  check("d", state.seen[0]["Idempotency-Key"] === "k2" && state.seen[1]["Idempotency-Key"] === "k2", JSON.stringify(state.seen));

  // e: an operation without the class idempotency-key gets no default key.
  for (const args of [
    { method: "GET", path: "/read", retryClass: "safe-read" },
    { method: "DELETE", path: "/mutate", retryClass: "non-retryable" },
    { method: "GET", path: "/plain" },
  ]) {
    reset([503, 200]);
    await outcome(request(fresh({ retry: retryPolicy() }), args));
    check("e", state.seen.length >= 1, `${args.path}: no request`);
    for (const headers of state.seen) {
      check("e", !hasKeyName(headers), `${args.path}: ${JSON.stringify(headers)}`);
    }
  }

  // f: an empty caller key counts as given: no default key, and the call is sent once.
  reset([503, 200]);
  const emptyKey = await outcome(request(fresh({ retry: retryPolicy(), headers: { "Idempotency-Key": "" } }), writeArgs));
  check("f", emptyKey.error !== undefined && statusOf(emptyKey.error) === 503, String(emptyKey.error));
  check("f", state.seen.length === 1, JSON.stringify(state.seen));
  check("f", state.seen[0]["Idempotency-Key"] === "", JSON.stringify(state.seen));

  // f: the default key is in no error text.
  reset([503, 503, 503]);
  const failed = await outcome(request(fresh({ retry: retryPolicy() }), writeArgs));
  check("f", failed.error !== undefined, "the call did not fail");
  const key = state.seen[0]["Idempotency-Key"];
  check("f", typeof key === "string" && key.length > 0, JSON.stringify(state.seen));
  for (const text of [
    String(failed.error),
    JSON.stringify(failed.error),
    failed.error?.message ?? "",
    inspect(failed.error, { depth: null }),
  ]) {
    check("f", !text.includes(key), `the key is in an error text: ${text}`);
  }
}

await keyCases();
console.log("ok");
"##;

fn key_contract(
    label: &str,
    http_client: HttpClient,
    transport: &str,
    mutate: bool,
) -> Result<(), String> {
    let root = temp_dir(label);
    let generated_dir = root.join("generated");
    let output = generate(SPEC, &opts(http_client)).expect("generate TypeScript client");
    output
        .write_to_dir(&generated_dir)
        .expect("write generated output");
    make_node_runnable(&generated_dir);
    if mutate {
        // Negative control: a client that makes a new key in each attempt.
        let runtime = generated_dir.join("runtime.ts");
        let before = fs::read_to_string(&runtime).expect("read generated runtime");
        let after = before.replacen(
            "    const release = await acquireAdmission(config, url);\n",
            "    args = { ...args, headers: { ...args.headers, \"Idempotency-Key\": (globalThis as any).crypto.randomUUID() } };\n    const release = await acquireAdmission(config, url);\n",
            1,
        );
        assert_ne!(before, after, "{label}: the mutation did not apply");
        fs::write(&runtime, after).expect("write mutated runtime");
    }
    if transport == "axios" {
        write_refresh_axios_stub(&root);
    }
    let script = root.join("contract.ts");
    fs::write(&script, KEY_CONTRACT.replace("__TRANSPORT__", transport))
        .expect("write key contract script");
    let run = Command::new("node")
        .arg("--experimental-strip-types")
        .arg("--no-warnings")
        .arg(&script)
        .output()
        .expect("spawn node");
    let stdout = String::from_utf8_lossy(&run.stdout).trim_end().to_string();
    if !run.status.success() || stdout != "ok" {
        return Err(format!(
            "{label} key contract failed\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stderr)
        ));
    }
    fs::remove_dir_all(root).expect("remove key contract temp directory");
    Ok(())
}

#[test]
fn fetch_backend_default_idempotency_key() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    key_contract("default-key-fetch", HttpClient::Fetch, "fetch", false)
        .expect("fetch backend default key");
}

#[test]
fn axios_backend_default_idempotency_key() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    key_contract("default-key-axios", HttpClient::Axios, "axios", false)
        .expect("axios backend default key");
}

#[test]
fn fetch_backend_fresh_key_per_attempt_fails_the_stable_key_check() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    let err = key_contract("fresh-key-fetch", HttpClient::Fetch, "fetch", true)
        .expect_err("a new key per attempt must fail the stable-key check");
    assert!(err.contains("Idempotency-Key"), "{err}");
}

#[test]
fn axios_backend_fresh_key_per_attempt_fails_the_stable_key_check() {
    if !node_is_installed() {
        eprintln!("skipping: node is not installed");
        return;
    }
    let err = key_contract("fresh-key-axios", HttpClient::Axios, "axios", true)
        .expect_err("a new key per attempt must fail the stable-key check");
    assert!(err.contains("Idempotency-Key"), "{err}");
}
