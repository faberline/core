# openapi-codegen

## Brief

`openapi-codegen` generates TypeScript, Python, and Rust client source from an
OpenAPI document. It provides versioned language targets, transport policy,
private trust, HTTP `QUERY`, and a runtime POST-twin fallback.

The generator turns an API description into client code. It does not decide
who may call the API or how a caller obtains a credential. An OpenAPI bearer
security scheme describes an Authorization header. It does not define token
discovery, Kubernetes ServiceAccount projection, Fleet policy, or RBAC.

## Primary workflow

1. Load one OpenAPI document and select TypeScript, Python, or Rust.
2. Select a versioned target profile when generated syntax must be pinned.
3. Generate models, operation methods, transport code, and target metadata.
4. Configure the generated client with its base URL, trust, and current static
   request options.

## Generate typed clients

The parser builds one language-neutral operation model. Each emitter creates
models and one method per supported JSON operation. `GeneratedOutput::write_to_dir`
writes the files and, for an explicit target, a deterministic
`.openapi-codegen.json` manifest.

The current manifest does not record the OpenAPI SHA, generator version,
caller-supplied service compatibility, or every runtime dependency. Those are
future output-provenance requirements. Generated source remains a build
artifact. This library does not publish language packages.

The supported languages are TypeScript, Python, and Rust. The generated source
is a build artifact. The OpenAPI document remains the service contract. This
library does not publish npm, PyPI, or crates.io packages.

## Select a target profile

`GenOptions::with_target` sets the explicit target contract. Options built
without it (`GenOptions::target()` is `None`) preserve the legacy output and
emit no target manifest. `with_target(profile)` or `generate_for_target`
enables version-aware syntax and records the selected compiler or language
floor.

| Language | Profiles | Current effect |
|---|---|---|
| Python | 3.11, 3.12, 3.13, 3.14 | Native union and `Self` syntax; 3.12 and later use PEP 695 type aliases. |
| TypeScript | 5.0 | Records the compiler floor. |
| Rust | 2021, 2024 | Rust 2024 escapes schema fields such as `gen` and preserves their wire names. |

Both outputs of the Rust client, with and without a target profile, send every
ordinary call on an async `reqwest` client inside a current-thread `tokio`
runtime, so a cancel or a deadline closes the connection at once. The legacy
output has no manifest, so a consumer adds `tokio = { version = "1", features =
["rt", "time"] }` itself. A legacy NDJSON upload still streams its body on the
blocking client.

A project can pin defaults in `codegen.toml` under `[targets]`.

## Generate a subset of operations

`GenOptions::with_operations(OperationSelection::new(ids)?)` generates only the
named `operationId`s and the component schemas they reach through `$ref`. The
same list can come from `codegen.toml` under `[operations] include = ["getTask"]`
through `OperationSelection::from_toml`. An empty list, a blank id or an unknown
id is an error. The sidecar manifest lists the include list in `operations`; it
has no `operations` key without a selection.

## Use QUERY and POST twins

OpenAPI 3.2 `query` operations produce an HTTP `QUERY` request with a JSON
body. Each generated client also supports a runtime POST fallback. An
`x-post-twin` extension selects a different path. Without that extension, the
sibling POST operation on the same path is the twin.

`additionalOperations` entries are parsed into the language-neutral model.
The emitters do not yet create typed methods for arbitrary methods other than
the dedicated `QUERY` path.

## Generate a Rust server skeleton

Set `with_emit_server(true)` in `GenOptions` to write a server module next to
the models. Set `with_emit_client(false)` when only the server is needed. The
output is `models.rs`, `server.rs` and `mod.rs`. The generated crate needs
`axum` 0.8 and `service-http`.

`server.rs` holds three things. A handler trait has one async method per
operation. Each operation has an error enum whose `IntoResponse` returns the
declared status with a `{error, message}` JSON body. The function
`router(handler, readiness, openapi_json)` serves every operation together
with the probe routes of `service-http`: `/healthz`, `/readyz`, `/metrics`,
`/openapi.json` and `/docs`. The probe routes come from
`service_http::standard_probe_routes_canonical_json`.

The server skeleton has limits. A successful call answers 200 or 204, not the
declared 2xx code. Header parameters, NDJSON operations and `QUERY` have no
route, and the generator warns about each one. The `openapi_json` function and
the readiness hook come from the caller. TypeScript and Python have no server
mode. See the `rust-server-skeleton` row in `STATUS.md`.

Gate: `cargo test -p openapi-codegen`.

## Configure transport and request headers

Generated clients provide bounded transport settings and private-CA trust. The
private trust replaces public roots. It does not add a private CA to the public
root set. There is no skip-verification option.

Legacy generation keeps credential access disabled and byte-compatible. An
explicit generation-time request-auth extension can add a generic file-bearer
provider. The provider is parameterized by its file, URL suffix, and schemes;
the shared library does not know Kubernetes or Lumen policy.

With the extension enabled, the generated client rereads the file once before
each eligible request. The caller selects the allowed HTTP schemes and one
exact DNS suffix at generation time. Lumen selects HTTP and HTTPS with
`.svc.cluster.local`. An explicit Authorization header wins without reading
the file. Missing, unreadable, empty, or whitespace-only files fail before
transport. Localhost, IP, Docker, external, lookalike, userinfo, path-spoofed,
and trailing-dot hosts do not read or send a token. TypeScript rejects an
eligible browser request before transport.

Current credential inputs are:

| Language | Current request credential surface |
|---|---|
| TypeScript | `ClientConfig.headers` can hold a fixed Authorization header. The generator can also add the file-bearer provider. |
| Python | `auth_token` or `default_headers` is copied when the client is created. The generator can also add the file-bearer provider. |
| Rust | The generator can add the file-bearer provider. |

The extension is opt-in. Calls through the legacy APIs do not read a
credential. See [current support](STATUS.md) and the
[dynamic provider outcome](ROADMAP.md#dynamic-request-auth-provider).

An operation with `x-retry-class` gets a retry loop in the three clients when the
app passes a retry policy. The policy reads `Retry-After` (seconds or HTTP date),
uses a capped exponential delay with jitter, stops at the caller's deadline and
on cancel, and takes an injectable clock. The defaults are 3 attempts, base
100 ms, cap 5 s and jitter 0.2. A client with no policy never retries. A client
with a token source (the file-bearer extension or the Managed profile) sends a
request one more time after a 401, with a fresh token, for a safe-read operation
or an idempotency-key operation that carries a non-empty key; this needs no retry
policy, and a second 401 is returned. The
generator does not decide that a service write is safe to retry. It creates a
default Idempotency-Key for each call of an idempotency-key operation: one key
for all attempts of the call, and a key that the caller sets wins. See [current support](STATUS.md) and the
[operation-aware retry outcome](ROADMAP.md#operation-aware-retry-hooks).

## Understand current output boundaries

The shared operation model reads `application/json` request bodies and JSON
responses. It also reads `application/x-ndjson` bodies: an NDJSON upload or
streaming response becomes a streaming method in all three languages (see
STATUS.md for the exact shape and limits). Other streaming media types have no
generated method today.

Rust methods decode declared non-success responses into a per-operation typed
error (`ApiError::Api`). Undeclared statuses and transport failures stay
`ApiError::Client`. TypeScript and Python methods still expose transport-level
HTTP failures only. Services own the meaning of those error bodies.

Type mapping is also not equal across languages. Rust unions fall back to
`serde_json::Value`, and Rust enums fall back to `String`. The TypeScript target
manifest does not yet list every runtime dependency needed by the emitted
source. See [current support](STATUS.md) for the exact boundaries and
[future outcomes](ROADMAP.md) for completion evidence.

The crate tests all emitters, but it does not yet provide one required
cross-language execution gate that fails when a selected toolchain is missing.

## Contract discovery

| Need | Source of truth |
|---|---|
| Public Rust API | `cargo doc -p openapi-codegen --no-deps` |
| OpenAPI parser and operation model | `crates/openapi-codegen/src/domain/ir/` |
| TypeScript emitter | `crates/openapi-codegen/src/domain/emit/ts/` |
| Python emitter | `crates/openapi-codegen/src/domain/emit/py/` |
| Rust emitter | `crates/openapi-codegen/src/domain/emit/rust/` |
| Target profiles and output manifest | `crates/openapi-codegen/src/domain/target.rs` and `domain/generation/output.rs` |
| Executable behavior | `cargo test -p openapi-codegen` |

## Capabilities

Every entry below is an equal library capability. Each source states its direct
contribution.

### Capability index

| Capability | ID | User promise | Sources |
|---|---|---|---|
| Multi-language client generation | `multi-language-client-generation` | Generate typed TypeScript, Python, and Rust clients from one OpenAPI document. | `crates/openapi-codegen` |
| Versioned target profiles | `versioned-target-profiles` | Pin generated syntax and runtime requirements to a declared language target. | `crates/openapi-codegen` |
| QUERY and POST-twin dispatch | `query-post-twin-dispatch` | Call OpenAPI `query` operations directly or through their documented POST twin. | `crates/openapi-codegen` |
| Transport and private trust | `transport-private-trust` | Generate bounded transports that can replace public trust with one private CA. | `crates/openapi-codegen` |
| Static request credentials | `static-request-credentials` | Supply fixed request headers in TypeScript and fixed token or header values in Python. | `crates/openapi-codegen` |
| Dynamic per-request auth provider | `dynamic-per-request-auth-provider` | Optionally read a current file bearer value immediately before an eligible request. | `crates/openapi-codegen` |

### Multi-language client generation

- ID: `multi-language-client-generation`
- Promise: Parse one OpenAPI contract and emit typed models and operation
  methods for TypeScript, Python, and Rust.
- Sources:
  - [`crates/openapi-codegen`](./) provides the parser, language-neutral model,
    name mapping, language emitters, and deterministic output writer.
- Gate: `cargo test -p openapi-codegen`

### Versioned target profiles

- ID: `versioned-target-profiles`
- Promise: Record and apply a selected Python, TypeScript, or Rust target
  without changing legacy output when no profile is selected.
- Sources:
  - [`crates/openapi-codegen`](./) provides target enums, version-aware syntax,
    requirements, project config loading, and the output manifest.
- Gate: `cargo test -p openapi-codegen`

### QUERY and POST-twin dispatch

- ID: `query-post-twin-dispatch`
- Promise: Generate `QUERY` methods and let the caller select their POST twin
  at runtime without changing request or response types.
- Sources:
  - [`crates/openapi-codegen`](./) provides OpenAPI 3.2 query parsing, twin
    resolution, language emission, and runtime fallback controls.
- Gate: `cargo test -p openapi-codegen`

### Transport and private trust

- ID: `transport-private-trust`
- Promise: Apply bounded connection behavior and verify a service against an
  explicit private CA and matching server name.
- Sources:
  - [`crates/openapi-codegen`](./) provides generated transport policy, private
    trust types, name checks, root replacement, and refusal behavior.
- Gate: `cargo test -p openapi-codegen`

### Static request credentials

- ID: `static-request-credentials`
- Promise: Let TypeScript and Python callers attach a fixed bearer value or
  fixed headers without claiming token discovery or rotation.
- Sources:
  - [`crates/openapi-codegen`](./) provides TypeScript default headers and Python
    construction-time token and header inputs.
- Gate: `cargo test -p openapi-codegen`

### Dynamic per-request auth provider

- ID: `dynamic-per-request-auth-provider`
- Promise: Optionally read a current file bearer value immediately before an
  eligible request.
- Sources:
  - [`crates/openapi-codegen`](./) provides the generic extension. Applications
    choose the file, URL suffix, and schemes.
- Gate: `cargo test -p openapi-codegen --locked`

## Supporting documents

| Document | Use it for |
|---|---|
| [STATUS.md](STATUS.md) | Current language and transport boundaries |
| [ROADMAP.md](ROADMAP.md) | Future generated-client outcomes and non-goals |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Edit rules and required verification |
| [OpenAPI Security Scheme Object](https://spec.openapis.org/oas/latest.html#security-scheme-object) | What an API security scheme describes |
