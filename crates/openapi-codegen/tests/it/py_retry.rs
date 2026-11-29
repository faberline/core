use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use openapi_codegen::{generate, GenOptions, Lang, PythonTarget, TargetProfile};

const SPEC: &str = r##"{
  "openapi": "3.1.0",
  "info": { "title": "Retry contract", "version": "1.0.0" },
  "paths": {
    "/read": {
      "get": {
        "operationId": "readThing",
        "x-retry-class": "safe-read",
        "responses": {
          "200": {
            "description": "ok",
            "content": {
              "application/json": {
                "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } }
              }
            }
          }
        }
      }
    },
    "/write": {
      "post": {
        "operationId": "writeThing",
        "x-retry-class": "idempotency-key",
        "responses": {
          "200": {
            "description": "ok",
            "content": {
              "application/json": {
                "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } }
              }
            }
          }
        }
      }
    },
    "/mutate": {
      "delete": {
        "operationId": "mutateThing",
        "x-retry-class": "non-retryable",
        "responses": {
          "200": {
            "description": "ok",
            "content": {
              "application/json": {
                "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } }
              }
            }
          }
        }
      }
    },
    "/plain": {
      "get": {
        "operationId": "plainThing",
        "responses": {
          "200": {
            "description": "ok",
            "content": {
              "application/json": {
                "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } }
              }
            }
          }
        }
      }
    }
  }
}"##;

fn opts() -> GenOptions {
    GenOptions::new(Lang::Py, PathBuf::new(), PathBuf::new(), "createClient").with_emit_hooks(false)
}

fn temp_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "openapi-codegen-retry-py-{label}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&path).expect("create retry Python temp directory");
    path
}

#[test]
fn generated_python_client_retry() {
    if Command::new("uv").arg("--version").output().is_err() {
        eprintln!("skipping: uv is not installed");
        return;
    }

    let root = temp_dir("contract");
    let target_opts = opts().with_target(TargetProfile::Python(PythonTarget::Py311));
    let output = generate(SPEC, &target_opts).expect("generate Python client");
    output
        .write_to_dir(&root.join("generated_api"))
        .expect("write generated output");

    let script = r##"import asyncio, pathlib, signal, sys, time, types
signal.alarm(30)
root = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(root))
from generated_api import AsyncClient, Client
from generated_api.client import CancelledError, DeadlineExceededError, RetryPolicy

class StatusError(Exception):
    def __init__(self, status):
        super().__init__("HTTP %d" % status)
        self.response = types.SimpleNamespace(status_code=status)

class Resp:
    def __init__(self, status):
        self.status = status
    def raise_for_status(self):
        if self.status >= 400:
            raise StatusError(self.status)
    def json(self):
        return {"ok": True}

class Script:
    """Plays one outcome per call: an int is a status, an exception is raised. The last outcome repeats."""
    def __init__(self, *plan):
        self.plan = list(plan)
        self.calls = 0
        self.headers = []
    def _next(self, headers):
        outcome = self.plan[min(self.calls, len(self.plan) - 1)]
        self.calls += 1
        self.headers.append(dict(headers))
        if isinstance(outcome, BaseException):
            raise outcome
        return Resp(outcome)
    def request(self, method, url, *, params, headers, json=None, data=None, content=None, timeout=None):
        return self._next(headers)

class AsyncScript(Script):
    async def request(self, method, url, *, params, headers, json=None, data=None, content=None, timeout=None):
        return self._next(headers)

FAST = RetryPolicy(max_attempts=3, delay=lambda attempt: 0)
MODES = ("sync", "async")

def new_script(mode, *plan):
    return Script(*plan) if mode == "sync" else AsyncScript(*plan)

def new_client(mode, script, **kw):
    if mode == "sync":
        return Client("http://x.example.internal", client=script, **kw)
    return AsyncClient("http://x.example.internal", client=script, **kw)

def call(mode, client, name, **kw):
    method = getattr(client, name)
    if mode == "sync":
        return method(**kw)
    return asyncio.run(method(**kw))

def expect(exc_type, fn):
    try:
        fn()
    except exc_type as exc:
        return exc
    raise AssertionError("expected %s" % exc_type.__name__)

def expect_status(mode, client, name, status):
    exc = expect(StatusError, lambda: call(mode, client, name))
    assert exc.response.status_code == status, (mode, exc.response.status_code)

OK = {"ok": True}

for mode in MODES:
    # (a) a safe read retries past two 503s and recovers
    s = new_script(mode, 503, 503, 200)
    assert call(mode, new_client(mode, s, retry=FAST), "read_thing") == OK, mode
    assert s.calls == 3, (mode, s.calls)

    # (b) the cap holds: three attempts, then the 503 reaches the caller
    s = new_script(mode, 503)
    expect_status(mode, new_client(mode, s, retry=FAST), "read_thing", 503)
    assert s.calls == 3, (mode, s.calls)

    # (c) a non-retryable operation is sent once
    s = new_script(mode, 503)
    expect_status(mode, new_client(mode, s, retry=FAST), "mutate_thing", 503)
    assert s.calls == 1, (mode, s.calls)

    # (d) an unclassified operation is sent once
    s = new_script(mode, 503)
    expect_status(mode, new_client(mode, s, retry=FAST), "plain_thing", 503)
    assert s.calls == 1, (mode, s.calls)

    # (e) idempotency-key without a key is sent once
    s = new_script(mode, 503)
    expect_status(mode, new_client(mode, s, retry=FAST), "write_thing", 503)
    assert s.calls == 1, (mode, s.calls)

    # (e2) idempotency-key with a key retries and sends the key each time
    s = new_script(mode, 503, 200)
    client = new_client(mode, s, retry=FAST, default_headers={"Idempotency-Key": "k1"})
    assert call(mode, client, "write_thing") == OK, mode
    assert s.calls == 2, (mode, s.calls)
    assert s.headers[0]["Idempotency-Key"] == "k1", (mode, s.headers)
    assert s.headers[1]["Idempotency-Key"] == "k1", (mode, s.headers)

    # (e3) an empty key does not count
    s = new_script(mode, 503)
    client = new_client(mode, s, retry=FAST, default_headers={"Idempotency-Key": ""})
    expect_status(mode, client, "write_thing", 503)
    assert s.calls == 1, (mode, s.calls)

    # (f) no policy means no retry
    s = new_script(mode, 503)
    expect_status(mode, new_client(mode, s), "read_thing", 503)
    assert s.calls == 1, (mode, s.calls)

    # (g) a status that is not retryable is sent once
    s = new_script(mode, 404)
    expect_status(mode, new_client(mode, s, retry=FAST), "read_thing", 404)
    assert s.calls == 1, (mode, s.calls)

    # (h) a connection reset is retried and recovers
    s = new_script(mode, ConnectionResetError(), 200)
    assert call(mode, new_client(mode, s, retry=FAST), "read_thing") == OK, mode
    assert s.calls == 2, (mode, s.calls)

    # (i) a deadline is not retried
    s = new_script(mode, TimeoutError())
    expect(DeadlineExceededError, lambda: call(mode, new_client(mode, s, retry=FAST), "read_thing", timeout=0.5))
    assert s.calls == 1, (mode, s.calls)

    # (j) the delay callable receives the attempt numbers 1 and 2
    delays = []
    policy = RetryPolicy(max_attempts=3, delay=lambda attempt: delays.append(attempt) or 0)
    s = new_script(mode, 503, 503, 200)
    assert call(mode, new_client(mode, s, retry=policy), "read_thing") == OK, mode
    assert delays == [1, 2], (mode, delays)

    # (k) max_attempts of one sends once
    s = new_script(mode, 503)
    one = RetryPolicy(max_attempts=1, delay=lambda attempt: 0)
    expect_status(mode, new_client(mode, s, retry=one), "read_thing", 503)
    assert s.calls == 1, (mode, s.calls)

# (l) async only: a cancel during the wait before a retry ends the call
async def cancel_case():
    ev = asyncio.Event()
    asyncio.get_running_loop().call_later(0.05, ev.set)
    s = AsyncScript(503)
    policy = RetryPolicy(max_attempts=3, delay=lambda attempt: 0.3)
    client = AsyncClient("http://x.example.internal", client=s, retry=policy)
    try:
        await client.read_thing(cancel_event=ev)
    except CancelledError:
        return s.calls
    raise AssertionError("expected CancelledError")

assert asyncio.run(cancel_case()) == 1

# (m) the default policy
assert RetryPolicy().max_attempts == 3
assert abs(RetryPolicy().delay(2) - 0.2) < 1e-9

print("ok")
"##;
    let script_path = root.join("contract.py");
    fs::write(&script_path, script).expect("write retry Python contract");
    let run = Command::new("uv")
        .arg("run")
        .arg("--quiet")
        .arg("--no-project")
        .arg("--python")
        .arg("3.13")
        .arg("--with")
        .arg("pydantic==2.12.5")
        .arg("python")
        .arg(&script_path)
        .arg(&root)
        .env("UV_CACHE_DIR", root.join("uv-cache"))
        .env("PYTHONPYCACHEPREFIX", root.join("pycache"))
        .output()
        .expect("spawn uv for the retry Python contract");
    assert!(
        run.status.success(),
        "execute generated retry Python client: exit {:?}\nstdout:\n{}\nstderr:\n{}",
        run.status.code(),
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        "ok",
        "retry Python contract stdout"
    );
    fs::remove_dir_all(root).expect("remove retry Python temp directory");
}

const RETRY_AFTER_SCRIPT: &str = r##"import asyncio, calendar, pathlib, signal, sys, types
signal.alarm(30)
root = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(root))
from generated_api import AsyncClient, Client
from generated_api.client import CancelledError, DeadlineExceededError, RetryPolicy

WALL = calendar.timegm((1994, 11, 6, 8, 49, 37, 0, 0, 0))  # Sun, 06 Nov 1994 08:49:37 GMT

class StatusError(Exception):
    def __init__(self, status, headers):
        super().__init__("HTTP %d" % status)
        self.response = types.SimpleNamespace(status_code=status, headers=headers)

class Resp:
    def __init__(self, status, headers):
        self.status = status
        self.headers = headers
    def raise_for_status(self):
        if self.status >= 400:
            raise StatusError(self.status, self.headers)
    def json(self):
        return {"ok": True}

class Script:
    """A plan entry is an int status or a (status, Retry-After value) tuple. The last entry repeats."""
    def __init__(self, *plan):
        self.plan = list(plan)
        self.calls = 0
        self.timeouts = []
    def _next(self, timeout):
        entry = self.plan[min(self.calls, len(self.plan) - 1)]
        self.calls += 1
        self.timeouts.append(timeout)
        if isinstance(entry, tuple):
            return Resp(entry[0], {"Retry-After": entry[1]})
        return Resp(entry, {})
    def request(self, method, url, *, params, headers, json=None, data=None, content=None, timeout=None):
        return self._next(timeout)

class AsyncScript(Script):
    async def request(self, method, url, *, params, headers, json=None, data=None, content=None, timeout=None):
        return self._next(timeout)

MODES = ("sync", "async")

def new_script(mode, *plan):
    return Script(*plan) if mode == "sync" else AsyncScript(*plan)

def new_client(mode, script, **kw):
    if mode == "sync":
        return Client("http://x.example.internal", client=script, **kw)
    return AsyncClient("http://x.example.internal", client=script, **kw)

def call(mode, client, name, **kw):
    method = getattr(client, name)
    if mode == "sync":
        return method(**kw)
    return asyncio.run(method(**kw))

def expect(exc_type, fn):
    try:
        fn()
    except exc_type as exc:
        return exc
    raise AssertionError("expected %s" % exc_type.__name__)

def expect_status(mode, client, name, status, **kw):
    exc = expect(StatusError, lambda: call(mode, client, name, **kw))
    assert exc.response.status_code == status, (mode, exc.response.status_code)

def seq(values):
    items = list(values)
    def nxt():
        return items.pop(0)
    return nxt

def make_sleeper(mode, sleeps, on_sleep=None):
    if mode == "sync":
        def sleeper(seconds):
            sleeps.append(seconds)
            if on_sleep is not None:
                on_sleep()
        return sleeper
    async def sleeper(seconds):
        sleeps.append(seconds)
        if on_sleep is not None:
            on_sleep()
    return sleeper

def policy(mode, sleeps, now=None, on_sleep=None, **over):
    now = now if now is not None else [0.0]
    base = dict(
        max_attempts=3,
        jitter=0.0,
        clock=lambda: now[0],
        wall_clock=lambda: WALL,
        sleep=make_sleeper(mode, sleeps, on_sleep),
    )
    base.update(over)
    return RetryPolicy(**base)

OK = {"ok": True}

for mode in MODES:
    # 0. 429 with Retry-After in seconds: the server value is the wait
    sleeps = []
    s = new_script(mode, (429, "2"), 200)
    assert call(mode, new_client(mode, s, retry=policy(mode, sleeps)), "read_thing") == OK, mode
    assert sleeps == [2.0], (mode, sleeps)
    assert s.calls == 2, (mode, s.calls)

    # 1. 429 with Retry-After as an HTTP date three seconds ahead
    sleeps = []
    s = new_script(mode, (429, "Sun, 06 Nov 1994 08:49:40 GMT"), 200)
    assert call(mode, new_client(mode, s, retry=policy(mode, sleeps)), "read_thing") == OK, mode
    assert sleeps == [3.0], (mode, sleeps)
    assert s.calls == 2, (mode, s.calls)

    # 2. a safe 503 with no header waits base_delay
    sleeps = []
    s = new_script(mode, 503, 200)
    assert call(mode, new_client(mode, s, retry=policy(mode, sleeps, base_delay=0.1)), "read_thing") == OK, mode
    assert sleeps == [0.1], (mode, sleeps)
    assert s.calls == 2, (mode, s.calls)

    # 3. a Retry-After above max_delay is capped
    sleeps = []
    s = new_script(mode, (429, "3600"), 200)
    assert call(mode, new_client(mode, s, retry=policy(mode, sleeps, max_delay=5.0)), "read_thing") == OK, mode
    assert sleeps == [5.0], (mode, sleeps)
    assert s.calls == 2, (mode, s.calls)

    # 4. exponential delay with a cap: 0.1, then 0.2 (cap 0.25), then 500 reaches the caller
    sleeps = []
    s = new_script(mode, 500)
    expect_status(mode, new_client(mode, s, retry=policy(mode, sleeps, base_delay=0.1, max_delay=0.25)), "read_thing", 500)
    assert sleeps == [0.1, 0.2], (mode, sleeps)
    assert s.calls == 3, (mode, s.calls)

    # 5. jitter bounds: with jitter 0.2 the first wait is in [0.8, 1.0), the second in [1.6, 2.0)
    sleeps = []
    s = new_script(mode, 503)
    pol = policy(mode, sleeps, base_delay=1.0, jitter=0.2, random=seq([0.0, 0.999]))
    expect_status(mode, new_client(mode, s, retry=pol), "read_thing", 503)
    assert abs(sleeps[0] - 0.8) < 1e-9, (mode, sleeps)
    assert abs(sleeps[1] - 2.0 * (0.8 + 0.2 * 0.999)) < 1e-9, (mode, sleeps)
    assert s.calls == 3, (mode, s.calls)

    # 6. the wait would pass the deadline: no sleep, DeadlineExceededError
    sleeps = []
    s = new_script(mode, (503, "30"))
    expect(DeadlineExceededError, lambda: call(mode, new_client(mode, s, retry=policy(mode, sleeps)), "read_thing", timeout=1.0))
    assert sleeps == [], (mode, sleeps)
    assert s.calls == 1, (mode, s.calls)

    # 7. the next attempt gets the time left: timeout 10.0, then 6.0 after a 4.0 s clock
    now = [0.0]
    sleeps = []
    def advance():
        now[0] = 4.0
    s = new_script(mode, 503, 200)
    pol = policy(mode, sleeps, now=now, on_sleep=advance, base_delay=0.1)
    assert call(mode, new_client(mode, s, retry=pol), "read_thing", timeout=10.0) == OK, mode
    assert sleeps == [0.1], (mode, sleeps)
    assert s.timeouts == [10.0, 6.0], (mode, s.timeouts)

    # 8. a 401 is not retried
    sleeps = []
    s = new_script(mode, 401)
    expect_status(mode, new_client(mode, s, retry=policy(mode, sleeps)), "read_thing", 401)
    assert sleeps == [], (mode, sleeps)
    assert s.calls == 1, (mode, s.calls)

    # 9. a 404 is not retried
    sleeps = []
    s = new_script(mode, 404)
    expect_status(mode, new_client(mode, s, retry=policy(mode, sleeps)), "read_thing", 404)
    assert sleeps == [], (mode, sleeps)
    assert s.calls == 1, (mode, s.calls)

    # 10. an unparsable Retry-After (soon) falls back to base_delay
    sleeps = []
    s = new_script(mode, (503, "soon"), 200)
    assert call(mode, new_client(mode, s, retry=policy(mode, sleeps, base_delay=0.1)), "read_thing") == OK, mode
    assert sleeps == [0.1], (mode, sleeps)
    assert s.calls == 2, (mode, s.calls)

    # 11. a negative Retry-After (-1) falls back to base_delay
    sleeps = []
    s = new_script(mode, (429, "-1"), 200)
    assert call(mode, new_client(mode, s, retry=policy(mode, sleeps, base_delay=0.1)), "read_thing") == OK, mode
    assert sleeps == [0.1], (mode, sleeps)
    assert s.calls == 2, (mode, s.calls)

    # 13. a custom delay callable still wins over the default backoff
    sleeps = []
    s = new_script(mode, 503, 200)
    assert call(mode, new_client(mode, s, retry=policy(mode, sleeps, delay=lambda attempt: 0.5)), "read_thing") == OK, mode
    assert sleeps == [0.5], (mode, sleeps)

# 12. async only: a cancel during the wait before a retry ends the call
async def cancel_case():
    ev = asyncio.Event()
    sleeps = []
    async def sleeper(seconds):
        sleeps.append(seconds)
        ev.set()
    script = AsyncScript(503)
    pol = RetryPolicy(max_attempts=3, jitter=0.0, base_delay=0.1, clock=lambda: 0.0, wall_clock=lambda: WALL, sleep=sleeper)
    client = AsyncClient("http://x.example.internal", client=script, retry=pol)
    try:
        await client.read_thing(cancel_event=ev)
    except CancelledError:
        return sleeps, script.calls
    raise AssertionError("expected CancelledError")

sleeps, calls = asyncio.run(cancel_case())
assert sleeps == [0.1], sleeps
assert calls == 1, calls

print("ok")
"##;

#[test]
fn generated_python_client_retry_after() {
    Command::new("uv")
        .arg("--version")
        .output()
        .expect("uv is required for the Python retry contract");

    let root = temp_dir("retry-after");
    let target_opts = opts().with_target(TargetProfile::Python(PythonTarget::Py311));
    let output = generate(SPEC, &target_opts).expect("generate Python client");
    output
        .write_to_dir(&root.join("generated_api"))
        .expect("write generated output");

    let script_path = root.join("retry_after.py");
    fs::write(&script_path, RETRY_AFTER_SCRIPT).expect("write Retry-After Python contract");
    let run = Command::new("uv")
        .arg("run")
        .arg("--quiet")
        .arg("--no-project")
        .arg("--python")
        .arg("3.13")
        .arg("--with")
        .arg("pydantic==2.12.5")
        .arg("python")
        .arg(&script_path)
        .arg(&root)
        .env("UV_CACHE_DIR", root.join("uv-cache"))
        .env("PYTHONPYCACHEPREFIX", root.join("pycache"))
        .output()
        .expect("spawn uv for the Retry-After Python contract");
    assert!(
        run.status.success(),
        "execute generated Retry-After Python client: exit {:?}\nstdout:\n{}\nstderr:\n{}",
        run.status.code(),
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        "ok",
        "Retry-After Python contract stdout"
    );
    fs::remove_dir_all(root).expect("remove Retry-After Python temp directory");
}
