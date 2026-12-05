use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use openapi_codegen::{
    generate, generate_with_auth, FileBearerAuth, FileBearerScheme, GenOptions, GenerationAuth,
    Lang, ManagedAuth, PythonTarget, TargetProfile,
};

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

    # (e) idempotency-key without a caller key gets a default key and is retried
    s = new_script(mode, 503)
    expect_status(mode, new_client(mode, s, retry=FAST), "write_thing", 503)
    assert s.calls == 3, (mode, s.calls)
    keys = {h["Idempotency-Key"] for h in s.headers}
    assert len(keys) == 1 and len(next(iter(keys))) == 36, (mode, s.headers)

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

/// The 401 contract. A client with a token source sends a safe-read call, or a
/// keyed write, one more time after a 401, with a fresh token.
const REFRESH_SCRIPT: &str = r##"import asyncio, pathlib, signal, sys, types
signal.alarm(60)
root = pathlib.Path(sys.argv[1]); mode = sys.argv[2]
token = pathlib.Path(sys.argv[3]); ca = pathlib.Path(sys.argv[4])
sys.path.insert(0, str(root))
from generated_api import AsyncClient, Client
from generated_api.client import CancelledError, DeadlineExceededError, RetryPolicy

TOKEN_PATH = "/var/run/secrets/kubernetes.io/serviceaccount/token"
real_read_text = pathlib.Path.read_text
state = {"token": "old"}
def fake_read_text(self, *args, **kwargs):
    if str(self) == TOKEN_PATH:
        if state["token"] is None:
            raise FileNotFoundError(TOKEN_PATH)
        return state["token"]
    return real_read_text(self, *args, **kwargs)
if mode == "managed":
    pathlib.Path.read_text = fake_read_text

def set_token(value):
    if mode == "managed":
        state["token"] = value
    else:
        token.write_text(value + "\n", encoding="utf-8")

if mode == "managed":
    BASE = "https://svc.example.internal"
elif mode == "file_bearer":
    BASE = "http://lumen.apps.svc.cluster.local:7373"
else:
    BASE = "http://x.example.internal"

class StatusError(Exception):
    def __init__(self, status):
        super().__init__("HTTP %d" % status)
        self.response = types.SimpleNamespace(status_code=status, headers={})

class Resp:
    def __init__(self, status): self.status = status
    def raise_for_status(self):
        if self.status >= 400: raise StatusError(self.status)
    def json(self): return {"ok": True}

class Script:
    """One outcome per call: an int is a status, an exception is raised. The last outcome repeats."""
    def __init__(self, *plan, on_401=None):
        self.plan = list(plan); self.on_401 = on_401
        self.calls = 0; self.auths = []; self.timeouts = []; self.headers = []
    def _next(self, headers, timeout):
        outcome = self.plan[min(self.calls, len(self.plan) - 1)]
        self.calls += 1
        self.auths.append(headers.get("Authorization")); self.timeouts.append(timeout)
        self.headers.append(dict(headers))
        if isinstance(outcome, BaseException): raise outcome
        if outcome == 401 and self.on_401: self.on_401()
        return Resp(outcome)
    def request(self, method, url, *, params, headers, json=None, data=None, content=None, timeout=None):
        return self._next(headers, timeout)

class AsyncScript(Script):
    async def request(self, method, url, *, params, headers, json=None, data=None, content=None, timeout=None):
        return self._next(headers, timeout)

NOSLEEP = lambda s: None
POLICY = RetryPolicy(max_attempts=3, jitter=0.0, sleep=NOSLEEP)
OK = {"ok": True}

def mk(kind, *plan, on_401=None):
    return (AsyncScript if kind == "async" else Script)(*plan, on_401=on_401)

def new_client(kind, script, **kw):
    extra = {"ca_path": str(ca)} if mode == "managed" else {}
    if kind == "sync":
        return Client(BASE, client=script, **extra, **kw)
    return AsyncClient(BASE, client=script, **extra, **kw)

def call(kind, client, name, **kw):
    method = getattr(client, name)
    return method(**kw) if kind == "sync" else asyncio.run(method(**kw))

def expect(exc_type, fn):
    try:
        fn()
    except exc_type as exc:
        return exc
    raise AssertionError("expected %s" % exc_type.__name__)

for kind in ("sync", "async"):
    # 9. the plain client has no token source: a 401 is sent once
    if mode == "plain":
        s = mk(kind, 401)
        exc = expect(StatusError, lambda: call(kind, new_client(kind, s), "read_thing"))
        assert exc.response.status_code == 401 and s.calls == 1, (kind, s.calls)
        s = mk(kind, 401)
        exc = expect(StatusError, lambda: call(kind, new_client(kind, s, retry=POLICY), "read_thing"))
        assert exc.response.status_code == 401 and s.calls == 1, (kind, s.calls)
        continue

    # 1. a 401, then a success with the fresh token
    set_token("old")
    s = mk(kind, 401, 200, on_401=lambda: set_token("new"))
    assert call(kind, new_client(kind, s), "read_thing") == OK, kind
    assert s.calls == 2 and s.auths == ["Bearer old", "Bearer new"], (kind, s.auths)

    # 1b. the same with a retry policy
    set_token("old")
    s = mk(kind, 401, 200, on_401=lambda: set_token("new"))
    assert call(kind, new_client(kind, s, retry=POLICY), "read_thing") == OK, kind
    assert s.calls == 2 and s.auths == ["Bearer old", "Bearer new"], (kind, s.auths)

    # 2. two 401s in a row: the second one is returned, exactly two requests
    set_token("old")
    s = mk(kind, 401)
    exc = expect(StatusError, lambda: call(kind, new_client(kind, s), "read_thing"))
    assert exc.response.status_code == 401 and s.calls == 2, (kind, s.calls)
    s = mk(kind, 401)
    exc = expect(StatusError, lambda: call(kind, new_client(kind, s, retry=POLICY), "read_thing"))
    assert exc.response.status_code == 401 and s.calls == 2, (kind, s.calls)

    # 3a. a write with no caller key gets a default key and is sent again with the fresh token
    set_token("old")
    s = mk(kind, 401, 200, on_401=lambda: set_token("new"))
    assert call(kind, new_client(kind, s), "write_thing") == OK, kind
    assert s.calls == 2 and s.auths == ["Bearer old", "Bearer new"], (kind, s.auths)
    assert s.headers[0]["Idempotency-Key"] == s.headers[1]["Idempotency-Key"], (kind, s.headers)

    # 3b. a keyed write is sent again with the fresh token
    set_token("old")
    s = mk(kind, 401, 200, on_401=lambda: set_token("new"))
    client = new_client(kind, s, default_headers={"Idempotency-Key": "k1"})
    assert call(kind, client, "write_thing") == OK, kind
    assert s.calls == 2 and s.auths == ["Bearer old", "Bearer new"], (kind, s.auths)

    # 3c. an empty Idempotency-Key is no key: sent once
    set_token("old")
    s = mk(kind, 401)
    client = new_client(kind, s, default_headers={"Idempotency-Key": ""})
    exc = expect(StatusError, lambda: call(kind, client, "write_thing"))
    assert exc.response.status_code == 401 and s.calls == 1, (kind, s.calls)

    # 3d. a non-retryable operation and an operation with no class are sent once
    for name in ("mutate_thing", "plain_thing"):
        set_token("old")
        s = mk(kind, 401)
        exc = expect(StatusError, lambda: call(kind, new_client(kind, s), name))
        assert exc.response.status_code == 401 and s.calls == 1, (kind, name, s.calls)

    # 4a. a timeout is a deadline, with no re-send
    set_token("old")
    s = mk(kind, TimeoutError())
    expect(DeadlineExceededError, lambda: call(kind, new_client(kind, s), "read_thing", timeout=0.1))
    assert s.calls == 1, (kind, s.calls)

    # 4b. no time is left for the re-send: deadline, one request
    now = [0.0]
    set_token("old")
    s = mk(kind, 401, 200, on_401=lambda: now.__setitem__(0, 1000.0))
    pol = RetryPolicy(clock=lambda: now[0], jitter=0.0, sleep=NOSLEEP)
    expect(DeadlineExceededError, lambda: call(kind, new_client(kind, s, retry=pol), "read_thing", timeout=0.5))
    assert s.calls == 1, (kind, s.calls)

    # 4c. the re-send gets the time left before the deadline
    now = [0.0]
    set_token("old")
    s = mk(kind, 401, 200, on_401=lambda: now.__setitem__(0, 4.0))
    pol = RetryPolicy(clock=lambda: now[0], jitter=0.0, sleep=NOSLEEP)
    assert call(kind, new_client(kind, s, retry=pol), "read_thing", timeout=10.0) == OK, kind
    assert s.calls == 2 and s.timeouts == [10.0, 6.0], (kind, s.timeouts)
    assert s.auths == ["Bearer old", "Bearer old"], (kind, s.auths)

    # 5. a fixed Authorization header is no token source: no re-send
    if mode == "file_bearer":
        set_token("old")
        s = mk(kind, 401)
        client = new_client(kind, s, default_headers={"Authorization": "Bearer fixed"})
        expect(StatusError, lambda: call(kind, client, "read_thing"))
        assert s.calls == 1 and s.auths == ["Bearer fixed"], (kind, s.auths)
        # a base URL that is not eligible has no token source either
        s = mk(kind, 401)
        client = (Client if kind == "sync" else AsyncClient)("http://x.example.internal", client=s)
        expect(StatusError, lambda: call(kind, client, "read_thing"))
        assert s.calls == 1, (kind, s.calls)

    # 6. a 404 is not retried
    set_token("old")
    s = mk(kind, 404)
    expect(StatusError, lambda: call(kind, new_client(kind, s), "read_thing"))
    assert s.calls == 1, (kind, s.calls)

    # 7. the 5xx retry is unchanged
    set_token("old")
    s = mk(kind, 503, 503, 200)
    assert call(kind, new_client(kind, s, retry=POLICY), "read_thing") == OK, kind
    assert s.calls == 3, (kind, s.calls)

    # 10. managed only: an unreadable token on the re-send fails closed
    if mode == "managed":
        set_token("old")
        s = mk(kind, 401, 200, on_401=lambda: state.__setitem__("token", None))
        exc = expect(ValueError, lambda: call(kind, new_client(kind, s), "read_thing"))
        assert "managed token" in str(exc) and s.calls == 1, (kind, s.calls)

# 8. async only: a cancel before the re-send ends the call
async def cancel_case():
    ev = asyncio.Event()
    s = mk("async", 401, 200, on_401=ev.set)
    try:
        await AsyncClient(BASE, client=s, **({"ca_path": str(ca)} if mode == "managed" else {})).read_thing(cancel_event=ev)
    except CancelledError:
        return s.calls
    raise AssertionError("expected CancelledError")

if mode != "plain":
    set_token("old")
    assert asyncio.run(cancel_case()) == 1

print("ok")
"##;

#[test]
fn generated_python_client_refresh_on_401() {
    Command::new("uv")
        .arg("--version")
        .output()
        .expect("uv is required for the Python 401 contract");

    let target_opts = opts().with_target(TargetProfile::Python(PythonTarget::Py311));

    let fb_root = temp_dir("refresh-fb");
    let fb_auth = GenerationAuth::new(
        Some(
            FileBearerAuth::new(
                fb_root.join("token"),
                ".svc.cluster.local",
                [FileBearerScheme::Http, FileBearerScheme::Https],
            )
            .expect("valid file bearer contract"),
        ),
        None,
    )
    .expect("valid auth selection");
    let fb_out = generate_with_auth(SPEC, &target_opts, &fb_auth)
        .expect("generate file bearer Python client");
    fb_out
        .write_to_dir(&fb_root.join("generated_api"))
        .expect("write file bearer output");

    let managed_root = temp_dir("refresh-managed");
    let managed_auth = GenerationAuth::new(
        None,
        Some(
            ManagedAuth::new(managed_root.join("ca.pem"), [FileBearerScheme::Https])
                .expect("valid managed contract"),
        ),
    )
    .expect("valid auth selection");
    let managed_out = generate_with_auth(SPEC, &target_opts, &managed_auth)
        .expect("generate managed Python client");
    managed_out
        .write_to_dir(&managed_root.join("generated_api"))
        .expect("write managed output");
    fs::write(
        managed_root.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nx\n-----END CERTIFICATE-----\n",
    )
    .expect("write managed CA");

    let plain_root = temp_dir("refresh-plain");
    let plain_out = generate(SPEC, &target_opts).expect("generate plain Python client");
    plain_out
        .write_to_dir(&plain_root.join("generated_api"))
        .expect("write plain output");

    let script_root = temp_dir("refresh-script");
    let script_path = script_root.join("refresh.py");
    fs::write(&script_path, REFRESH_SCRIPT).expect("write refresh Python contract");

    for (mode, root) in [
        ("file_bearer", &fb_root),
        ("managed", &managed_root),
        ("plain", &plain_root),
    ] {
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
            .arg(root)
            .arg(mode)
            .arg(root.join("token"))
            .arg(root.join("ca.pem"))
            .env("UV_CACHE_DIR", root.join("uv-cache"))
            .env("PYTHONPYCACHEPREFIX", root.join("pycache"))
            .output()
            .expect("spawn uv for the refresh Python contract");
        assert!(
            run.status.success(),
            "{mode}: execute generated refresh Python client: exit {:?}\nstdout:\n{}\nstderr:\n{}",
            run.status.code(),
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).trim(),
            "ok",
            "{mode}: refresh Python contract stdout"
        );
    }

    for root in [&fb_root, &managed_root, &plain_root, &script_root] {
        fs::remove_dir_all(root).expect("remove refresh Python temp directory");
    }
}

/// Python helpers of the default `Idempotency-Key` contract. The loops below
/// run after this prelude.
const KEY_PRELUDE: &str = r##"import asyncio, pathlib, signal, sys, types
signal.alarm(30)
root = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(root))
from generated_api import AsyncClient, Client
from generated_api.client import RetryPolicy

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
    """Plays one status per call. The last status repeats. It records the headers of each request."""
    def __init__(self, *plan):
        self.plan = list(plan)
        self.calls = 0
        self.headers = []
    def _next(self, headers):
        outcome = self.plan[min(self.calls, len(self.plan) - 1)]
        self.calls += 1
        self.headers.append(dict(headers))
        return Resp(outcome)
    def request(self, method, url, *, params, headers, json=None, data=None, content=None, timeout=None):
        return self._next(headers)

class AsyncScript(Script):
    async def request(self, method, url, *, params, headers, json=None, data=None, content=None, timeout=None):
        return self._next(headers)

FAST = RetryPolicy(max_attempts=3, delay=lambda attempt: 0)
MODES = ("sync", "async")
OK = {"ok": True}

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

def assert_stable(headers):
    """Every request of one call carries the same UUID key."""
    keys = [h["Idempotency-Key"] for h in headers]
    if not (isinstance(keys[0], str) and len(keys[0]) == 36):
        raise AssertionError("not a UUID: %r" % (keys[0],))
    if any(k != keys[0] for k in keys):
        raise AssertionError("key changes between attempts: %r" % (keys,))

"##;

/// The stable-key check alone (a and b). The negative control runs this one.
const KEY_STABLE_LOOP: &str = r##"for mode in MODES:
    # a/b: one key for the call, made before the first attempt, the same key on each retry
    s = new_script(mode, 503, 503, 200)
    assert call(mode, new_client(mode, s, retry=FAST), "write_thing") == OK, mode
    assert s.calls == 3, (mode, s.calls)
    assert_stable(s.headers)

print("ok")
"##;

/// The full contract for the default idempotency key, sync and async.
const KEY_FULL_LOOP: &str = r##"for mode in MODES:
    # a/b: one key for the call, made before the first attempt, the same key on each retry
    s = new_script(mode, 503, 503, 200)
    client = new_client(mode, s, retry=FAST)
    assert call(mode, client, "write_thing") == OK, mode
    assert s.calls == 3, (mode, s.calls)
    assert_stable(s.headers)

    # c: a new call on the same client gets a new key
    assert call(mode, client, "write_thing") == OK, mode
    assert s.calls == 4, (mode, s.calls)
    assert s.headers[3]["Idempotency-Key"] != s.headers[0]["Idempotency-Key"], (mode, s.headers)

    # d: a caller key wins, in any case, and no second key is added
    s = new_script(mode, 503, 200)
    client = new_client(mode, s, retry=FAST, default_headers={"idempotency-key": "k1"})
    assert call(mode, client, "write_thing") == OK, mode
    assert [h.get("idempotency-key") for h in s.headers] == ["k1", "k1"], (mode, s.headers)
    for h in s.headers:
        assert "Idempotency-Key" not in h, (mode, h)
    s = new_script(mode, 503, 200)
    client = new_client(mode, s, retry=FAST, default_headers={"Idempotency-Key": "k1"})
    assert call(mode, client, "write_thing") == OK, mode
    assert [h.get("Idempotency-Key") for h in s.headers] == ["k1", "k1"], (mode, s.headers)

    # e: an operation without the class idempotency-key gets no default key
    for name in ("read_thing", "mutate_thing", "plain_thing"):
        s = new_script(mode, 200)
        assert call(mode, new_client(mode, s), name) == OK, (mode, name)
        for h in s.headers:
            assert not any(str(k).casefold() == "idempotency-key" for k in h), (mode, name, h)

    # f: the key is in no error text
    s = new_script(mode, 503, 503, 503)
    exc = expect(StatusError, lambda: call(mode, new_client(mode, s, retry=FAST), "write_thing"))
    assert s.calls == 3, (mode, s.calls)
    key = s.headers[0]["Idempotency-Key"]
    assert key not in str(exc) and key not in repr(exc), (mode, key)

print("ok")
"##;

/// Builds a full check script: the shared prelude, then one loop.
fn key_script(loop_text: &str) -> String {
    format!("{KEY_PRELUDE}{loop_text}")
}

/// Writes the script and runs it the way the other contracts do. Returns the
/// output of the run when it fails.
fn key_contract(root: &Path, script_text: &str) -> Result<(), String> {
    let script_path = root.join("idempotency_key.py");
    fs::write(&script_path, script_text).expect("write idempotency-key Python contract");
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
        .arg(root)
        .env("UV_CACHE_DIR", root.join("uv-cache"))
        .env("PYTHONPYCACHEPREFIX", root.join("pycache"))
        .output()
        .expect("spawn uv for the idempotency-key Python contract");
    if run.status.success() {
        return Ok(());
    }
    Err(format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        run.status.code(),
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    ))
}

fn generate_py_client_into(root: &Path) {
    let target_opts = opts().with_target(TargetProfile::Python(PythonTarget::Py311));
    let output = generate(SPEC, &target_opts).expect("generate Python client");
    output
        .write_to_dir(&root.join("generated_api"))
        .expect("write generated output");
}

#[test]
fn generated_python_client_default_idempotency_key() {
    if Command::new("uv").arg("--version").output().is_err() {
        eprintln!("skipping: uv is not installed");
        return;
    }

    let root = temp_dir("idempotency-key");
    generate_py_client_into(&root);
    key_contract(&root, &key_script(KEY_FULL_LOOP)).expect("default idempotency key contract");
    fs::remove_dir_all(root).expect("remove idempotency-key Python temp directory");
}

#[test]
fn generated_python_client_fresh_key_per_attempt_fails_the_stable_key_check() {
    if Command::new("uv").arg("--version").output().is_err() {
        eprintln!("skipping: uv is not installed");
        return;
    }

    let root = temp_dir("idempotency-key-negative");
    generate_py_client_into(&root);

    // The mutation: each retry attempt replaces the key with a new one.
    let client_path = root.join("generated_api").join("client.py");
    let before = fs::read_to_string(&client_path).expect("read generated client");
    let after = before.replace(
        "            _attempt += 1\n",
        "            _attempt += 1\n            _headers = _with_idempotency_key({k: v for k, v in _headers.items() if str(k).casefold() != \"idempotency-key\"})\n",
    );
    assert_ne!(
        before, after,
        "the mutation must change the generated client"
    );
    fs::write(&client_path, after).expect("write mutated client");

    let err = key_contract(&root, &key_script(KEY_STABLE_LOOP))
        .expect_err("a fresh key on each attempt must fail the stable key check");
    assert!(err.contains("AssertionError"), "{err}");
    fs::remove_dir_all(root).expect("remove idempotency-key negative temp directory");
}
