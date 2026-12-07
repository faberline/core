use super::*;
use crate::build_type_map;
use crate::ir::openapi::Spec;
use crate::ir::operations;

fn render() -> String {
    let s: Spec = serde_json::from_str(r##"{"paths":{}}"##).unwrap();
    let tm = build_type_map(&s);
    emit(&operations::build(&s), &tm, None)
}

#[test]
fn a_private_ca_replaces_the_public_roots_rather_than_joining_them() {
    let out = render();
    assert!(
        out.contains(".tls_built_in_root_certs(false)"),
        "keeping the public roots means any public CA can still vouch for this \
         name, which is the thing a private trust domain exists to prevent"
    );
    assert!(out.contains(".add_root_certificate(anchor)"));
}

#[test]
fn the_verified_name_must_be_the_addressed_name() {
    let out = render();
    assert!(out.contains("if addressed != trust.server_name {"));
    assert!(out.contains("fn addressed_host(base_url: &str) -> &str {"));
}

#[test]
fn no_generated_client_offers_to_skip_verification() {
    let out = render();
    for weakening in [
        "danger_accept_invalid_certs",
        "danger_accept_invalid_hostnames",
        "insecure",
        "skip_verify",
    ] {
        assert!(
            !out.contains(weakening),
            "generated clients must not ship {weakening}: the fix for an unverifiable \
             server is the anchor or the name, not the check"
        );
    }
}

fn render_spec(json: &str) -> String {
    let s: Spec = serde_json::from_str(json).unwrap();
    let tm = build_type_map(&s);
    emit(&operations::build(&s), &tm, None)
}

const GET_TASK_SPEC: &str = r##"{
  "paths": {
    "/tasks/{id}": {
      "get": {
        "operationId": "getTask",
        "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
        "responses": {
          "200": {"description": "ok", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Task"}}}},
          "404": {"description": "missing", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/ErrorEnvelope"}}}},
          "4XX": {"description": "client", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/ErrorEnvelope"}}}},
          "default": {"description": "other"}
        }
      }
    }
  },
  "components": {"schemas": {
    "Task": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]},
    "ErrorEnvelope": {"type": "object", "properties": {"error": {"type": "string"}, "message": {"type": "string"}}, "required": ["error", "message"]}
  }}
}"##;

#[test]
fn declared_errors_get_a_typed_enum_and_apierror_result() {
    let out = render_spec(GET_TASK_SPEC);
    assert!(out.contains("pub enum GetTaskError {"), "{out}");
    assert!(out.contains("Status404(ErrorEnvelope),"), "{out}");
    assert!(out.contains("Status4XX(ErrorEnvelope),"), "{out}");
    assert!(out.contains("Default(String),"), "{out}");
    assert!(out.contains("pub enum ApiError<E> {"), "{out}");
    assert!(out.contains("-> ApiResult<Task, GetTaskError> {"), "{out}");
}

#[test]
fn declared_errors_dispatch_by_status() {
    let out = render_spec(GET_TASK_SPEC);
    assert!(
        out.contains("404 => Err(ApiError::Api(GetTaskError::Status404(resp.json()?))),"),
        "{out}"
    );
    assert!(
        out.contains("400..=499 => Err(ApiError::Api(GetTaskError::Status4XX(resp.json()?))),"),
        "{out}"
    );
    assert!(
        out.contains("_ => Err(ApiError::Api(GetTaskError::Default(resp.text()?))),"),
        "{out}"
    );
}

#[test]
fn an_operation_without_declared_errors_keeps_client_result() {
    let out = render_spec(
        r##"{"paths":{"/ping":{"get":{"operationId":"ping",
          "responses":{"200":{"description":"ok"}}}}}}"##,
    );
    assert!(out.contains("-> ClientResult<()> {"), "{out}");
    assert!(!out.contains("ApiError"), "{out}");
    assert!(!out.contains("ApiResult"), "{out}");
}

#[test]
fn an_undeclared_status_falls_back_to_error_for_status() {
    let out = render_spec(
        r##"{"paths":{"/tasks/{id}":{"get":{"operationId":"getTask",
          "parameters":[{"name":"id","in":"path","required":true,"schema":{"type":"string"}}],
          "responses":{
            "200":{"description":"ok","content":{"application/json":{"schema":{"type":"object"}}}},
            "404":{"description":"missing","content":{"application/json":{"schema":{"type":"object"}}}}}}}}}"##,
    );
    assert!(out.contains("expect_err(\"4xx or 5xx status\")"), "{out}");
    assert!(!out.contains("Default("), "{out}");
}

#[test]
fn ndjson_operation_is_emitted_as_stream() {
    let out = render_spec(
        r##"{"paths":{"/logs":{"post":{"operationId":"uploadLogs",
  "requestBody":{"required":true,"content":{"application/x-ndjson":{"schema":{"type":"object"}}}},
  "responses":{"200":{"description":"ok","content":{"application/x-ndjson":{"schema":{"type":"string"}}}}}}}}}"##,
    );
    let sig_start = out.find("fn upload_logs(").expect("method is emitted");
    let sig_end = out[sig_start..].find('{').unwrap() + sig_start;
    let sig = &out[sig_start..sig_end];
    assert!(sig.contains("body: impl Iterator<Item = "), "{sig}");
    assert!(
        sig.ends_with("-> ClientResult<NdjsonRecords<String>> "),
        "{sig}"
    );
}

const NDJSON_ITEM: &str = r##""components":{"schemas":{"Item":{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}}}"##;

#[test]
fn ndjson_upload_method_takes_an_iterator() {
    let out = render_spec(&format!(
        r##"{{"paths":{{"/items":{{"post":{{"operationId":"uploadItems",
  "requestBody":{{"required":true,"content":{{"application/x-ndjson":{{"schema":{{"$ref":"#/components/schemas/Item"}}}}}}}},
  "responses":{{"200":{{"description":"ok","content":{{"application/json":{{"schema":{{"$ref":"#/components/schemas/Item"}}}}}}}}}}}}}}}},{NDJSON_ITEM}}}"##
    ));
    assert!(
        out.contains("pub fn upload_items(&self, body: impl Iterator<Item = Item> + Send + 'static) -> ClientResult<Item> {"),
        "{out}"
    );
    assert!(
        out.contains("req = req.header(\"Content-Type\", \"application/x-ndjson\").body(reqwest::blocking::Body::new(NdjsonBodyReader::new(body)));"),
        "{out}"
    );
    assert!(
        out.contains("struct NdjsonBodyReader<I: Iterator> {"),
        "{out}"
    );
}

#[test]
fn ndjson_response_method_returns_a_record_iterator() {
    let out = render_spec(&format!(
        r##"{{"paths":{{"/items":{{"get":{{"operationId":"listItems",
  "responses":{{"200":{{"description":"ok","content":{{"application/x-ndjson":{{"schema":{{"$ref":"#/components/schemas/Item"}}}}}}}}}}}}}}}},{NDJSON_ITEM}}}"##
    ));
    assert!(
        out.contains("pub fn list_items(&self) -> ClientResult<NdjsonRecords<Item>> {"),
        "{out}"
    );
    assert!(out.contains("let slot = self.acquire_slot()?;"), "{out}");
    assert!(out.contains("Ok(NdjsonRecords::new(resp, slot))"), "{out}");
    assert!(
        out.contains("req = req.header(\"Accept\", \"application/x-ndjson\");"),
        "{out}"
    );
    assert!(out.contains("pub struct NdjsonRecords<T> {"), "{out}");
}

#[test]
fn ndjson_adds_a_typed_parse_error() {
    let out = render_spec(&format!(
        r##"{{"paths":{{"/items":{{"get":{{"operationId":"listItems",
  "responses":{{"200":{{"description":"ok","content":{{"application/x-ndjson":{{"schema":{{"$ref":"#/components/schemas/Item"}}}}}}}}}}}}}}}},{NDJSON_ITEM}}}"##
    ));
    assert!(
        out.contains("Ndjson { line: usize, reason: String },"),
        "{out}"
    );
    assert!(
        out.contains("Self::Trust(_) | Self::Ndjson { .. } => None,"),
        "{out}"
    );
}

#[test]
fn json_only_client_has_no_ndjson_output() {
    let out = render_spec(
        r##"{"paths":{"/pets":{"get":{"operationId":"listPets","responses":{"200":{"description":"ok","content":{"application/json":{"schema":{"type":"array","items":{"type":"string"}}}}}}}}}}"##,
    );
    assert!(!out.contains("Ndjson"), "{out}");
    assert!(!out.contains("NdjsonRecords"), "{out}");
    assert!(!out.contains("NdjsonBodyReader"), "{out}");
}

fn managed_out() -> String {
    let s: Spec = serde_json::from_str(
        r##"{"paths":{"/ping":{"get":{"operationId":"ping","responses":{"204":{"description":"ok"}}}}}}"##,
    )
    .unwrap();
    let tm = build_type_map(&s);
    let managed =
        crate::domain::ManagedAuth::new("/etc/ca/ca.crt", [crate::domain::FileBearerScheme::Https])
            .unwrap();
    emit_with(&operations::build(&s), &tm, None, Some(&managed))
}

#[test]
fn managed_client_takes_a_ca_path_input() {
    let out = managed_out();
    assert!(
        out.contains("const MANAGED_CA_PATH: &str = \"/etc/ca/ca.crt\";"),
        "{out}"
    );
    assert!(
        out.contains("pub fn with_ca_path(base_url: impl Into<String>, policy: TransportPolicy, ca_path: impl Into<std::path::PathBuf>) -> ClientResult<Self>"),
        "{out}"
    );
    assert!(
        out.contains("Self::with_ca_path(base_url, policy, MANAGED_CA_PATH)"),
        "{out}"
    );
}

#[test]
fn managed_client_refuses_non_https_before_transport() {
    let out = managed_out();
    assert!(
        out.contains("managed clients accept only https: URLs"),
        "{out}"
    );
    assert!(out.contains(".https_only(true)"), "{out}");
    let guard = out
        .find("attach_managed(&self.base_url, &self.ca_path, &mut request_headers)?;")
        .expect("managed method attaches the token before sending");
    let slot = out
        .find("let _slot = self.acquire_slot_with(options.cancel.as_ref())?;")
        .expect("method acquires a slot");
    let send = out.find("http.execute(").expect("method sends");
    assert!(guard < slot, "{out}");
    assert!(guard < send, "{out}");
}

#[test]
fn managed_client_uses_the_fixed_token_path() {
    let out = managed_out();
    assert!(
        out.contains("const MANAGED_TOKEN_PATH: &str = \"/var/run/secrets/kubernetes.io/serviceaccount/token\";"),
        "{out}"
    );
    assert!(
        out.contains("managed_read(std::path::Path::new(MANAGED_TOKEN_PATH), \"token\")?"),
        "{out}"
    );
    assert!(!out.contains("FILE_BEARER"), "{out}");
    assert!(!out.contains("attach_file_bearer"), "{out}");
}

#[test]
fn managed_client_fails_before_transport_on_an_empty_token_or_ca() {
    let out = managed_out();
    assert!(out.contains("managed {what} is unavailable"), "{out}");
    assert!(out.contains("managed {what} is empty"), "{out}");
    assert!(
        out.contains("managed_read(ca_path, \"CA bundle\")?"),
        "{out}"
    );
    assert!(
        out.contains("managed_read(&ca_path, \"CA bundle\")?"),
        "{out}"
    );
}

#[test]
fn managed_client_never_retries_without_the_token() {
    let out = managed_out();
    assert_eq!(out.matches("http.execute(").count(), 1, "{out}");
    assert!(
        out.contains("headers.insert(AUTHORIZATION, value);"),
        "{out}"
    );
    assert!(out.contains("value.set_sensitive(true);"), "{out}");
    let refusal = out.find("accept only https").expect("https check exists");
    let token_read = out
        .find("std::path::Path::new(MANAGED_TOKEN_PATH)")
        .expect("token read exists");
    assert!(refusal < token_read, "{out}");
}

#[test]
fn managed_client_trusts_only_the_ca_and_has_no_public_fallback() {
    let out = managed_out();
    assert!(out.contains(".tls_built_in_root_certs(false)"), "{out}");
    assert!(out.contains(".add_root_certificate(anchor)"), "{out}");
    // The shared `PrivateTrust` doc comment still names `with_private_ca`; the
    // constructor itself must be absent.
    assert!(!out.contains("pub fn with_private_ca"), "{out}");
    assert!(!out.contains("danger_accept_invalid_certs"), "{out}");
    assert!(!out.contains("danger_accept_invalid_hostnames"), "{out}");
}

#[test]
fn non_managed_client_is_unchanged() {
    let s: Spec = serde_json::from_str(
        r##"{"paths":{"/ping":{"get":{"operationId":"ping","responses":{"204":{"description":"ok"}}}}}}"##,
    )
    .unwrap();
    let tm = build_type_map(&s);
    let ops = operations::build(&s);
    let plain = emit(&ops, &tm, None);
    assert_eq!(plain, emit_with(&ops, &tm, None, None));
    assert!(plain.contains("pub fn new(base_url: impl Into<String>) -> Self"));
    assert!(plain.contains("with_private_ca"));
    for needle in ["MANAGED_", "attach_managed", "ca_path", "Managed("] {
        assert!(!plain.contains(needle), "{needle} leaked into {plain}");
    }
}

const PING_SPEC: &str = r##"{
  "paths": {
    "/ping": {
      "get": {
        "operationId": "ping",
        "responses": {
          "200": {"description": "ok", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Pong"}}}}
        }
      }
    }
  },
  "components": {"schemas": {
    "Pong": {"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"]}
  }}
}"##;

#[test]
fn rust_methods_have_a_with_twin_and_the_old_signature() {
    let out = render_spec(PING_SPEC);
    assert!(out.contains("pub fn ping(&self) -> ClientResult<"), "{out}");
    assert!(
        out.contains("pub fn ping_with(&self, options: CallOptions) -> ClientResult<"),
        "{out}"
    );
    assert!(
        out.contains("self.ping_with(CallOptions::default())"),
        "{out}"
    );
    assert!(out.contains("DeadlineExceeded(Duration),"), "{out}");
    assert!(out.contains("    Cancelled,"), "{out}");
    assert!(out.contains("pub struct CancelToken("), "{out}");
    assert!(out.contains("pub struct CallOptions {"), "{out}");
}

#[test]
fn ndjson_methods_get_no_with_twin() {
    let out = render_spec(
        r##"{
  "paths": {
    "/items": {
      "post": {
        "operationId": "uploadItems",
        "requestBody": {"required": true, "content": {"application/x-ndjson": {"schema": {"type": "object"}}}},
        "responses": {"204": {"description": "stored"}}
      }
    }
  },
  "components": {"schemas": {}}
}"##,
    );
    assert!(out.contains("pub fn upload_items(&self"), "{out}");
    assert!(!out.contains("upload_items_with"), "{out}");
}

#[test]
fn declared_error_operations_keep_their_result_type_in_the_twin() {
    let out = render_spec(GET_TASK_SPEC);
    assert!(
        out.contains(
            "pub fn get_task_with(&self, id: String, options: CallOptions) -> ApiResult<Task, GetTaskError> {"
        ),
        "{out}"
    );
    assert!(
        out.contains("send_with_options(&self.http_async, req, &options)?;"),
        "{out}"
    );
}

#[test]
fn a_classified_operation_emits_its_retry_class() {
    let out = render_spec(
        r##"{"paths":{
  "/thing":{"get":{"operationId":"getThing","x-retry-class":"safe-read","responses":{"200":{"description":"ok"}}}},
  "/thing/create":{"post":{"operationId":"postThing","x-retry-class":"idempotency-key","responses":{"200":{"description":"ok"}}}}
}}"##,
    );
    assert!(
        out.contains("pub const GET_THING_RETRY_CLASS: RetryClass = RetryClass::SafeRead;"),
        "{out}"
    );
    assert!(
        out.contains("pub const POST_THING_RETRY_CLASS: RetryClass = RetryClass::IdempotencyKey;"),
        "{out}"
    );
    assert!(
        out.contains(
            "send_with_retry(&self.http_async, &self.policy, req, &options, RetryClass::SafeRead)"
        ),
        "{out}"
    );
}

#[test]
fn an_unclassified_operation_emits_no_retry_class() {
    let out = render_spec(
        r##"{"paths":{"/thing":{"get":{"operationId":"getThing","responses":{"200":{"description":"ok"}}}}}}"##,
    );
    assert!(!out.contains("_RETRY_CLASS"), "{out}");
    assert!(!out.contains("send_with_retry(&self.policy"), "{out}");
    assert!(
        out.contains("send_with_options(&self.http_async, req, &options)"),
        "{out}"
    );
}

#[test]
fn the_retry_policy_is_opt_in() {
    let out = render();
    assert!(out.contains("pub retry: Option<RetryPolicy>,"), "{out}");
    assert!(out.contains("retry: None,"), "{out}");
}

#[test]
fn the_retry_policy_has_a_bounded_backoff_and_a_clock() {
    let out = render();
    for needle in [
        "pub base_delay: Duration,",
        "pub max_delay: Duration,",
        "pub jitter: f64,",
        "pub clock: Arc<dyn RetryClock>,",
        "pub trait RetryClock",
        "fn parse_http_date(",
        "reqwest::header::RETRY_AFTER",
        "clock.sleep(delay)",
    ] {
        assert!(out.contains(needle), "missing `{needle}`: {out}");
    }
}

fn file_bearer_out(json: &str) -> String {
    let s: Spec = serde_json::from_str(json).unwrap();
    let tm = build_type_map(&s);
    let auth = crate::domain::FileBearerAuth::new(
        "/var/run/secrets/token",
        ".svc.cluster.local",
        [crate::domain::FileBearerScheme::Http],
    )
    .unwrap();
    emit_with(&operations::build(&s), &tm, Some(&auth), None)
}

const SAFE_READ_SPEC: &str = r##"{"paths":{
  "/thing":{"get":{"operationId":"getThing","x-retry-class":"safe-read","responses":{"200":{"description":"ok"}}}},
  "/plain":{"get":{"operationId":"getPlain","responses":{"200":{"description":"ok"}}}}
}}"##;

#[test]
fn file_bearer_client_emits_send_with_refresh() {
    let out = file_bearer_out(SAFE_READ_SPEC);
    assert!(out.contains("fn send_with_refresh("), "{out}");
    assert!(
        out.contains("RetryClass::SafeRead => req.try_clone(),"),
        "{out}"
    );
    assert!(
        out.contains("let token_source = !request_headers.contains_key(reqwest::header::AUTHORIZATION) && file_bearer_target_is_eligible(&self.base_url);"),
        "{out}"
    );
    assert!(
        out.contains("send_with_refresh(&self.http_async, &self.policy, req, &options, RetryClass::SafeRead, token_source, &||"),
        "{out}"
    );
}

#[test]
fn managed_client_emits_send_with_refresh() {
    let out = managed_out_for(SAFE_READ_SPEC);
    assert!(out.contains("fn send_with_refresh("), "{out}");
    assert!(out.contains("let token_source = true;"), "{out}");
    assert!(
        out.contains("attach_managed(&self.base_url, &self.ca_path, &mut h)?;"),
        "{out}"
    );
}

#[test]
fn client_without_a_token_source_has_no_refresh() {
    let out = render_spec(SAFE_READ_SPEC);
    assert!(!out.contains("send_with_refresh"), "{out}");
    assert!(
        out.contains(
            "send_with_retry(&self.http_async, &self.policy, req, &options, RetryClass::SafeRead)"
        ),
        "{out}"
    );
}

#[test]
fn ndjson_and_unclassified_calls_keep_the_old_send() {
    let out = file_bearer_out(
        r##"{"paths":{"/plain":{"get":{"operationId":"getPlain","responses":{"200":{"description":"ok"}}}},"/items":{"get":{"operationId":"listItems","responses":{"200":{"description":"ok","content":{"application/x-ndjson":{"schema":{"$ref":"#/components/schemas/Item"}}}}}}}},"components":{"schemas":{"Item":{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}}}}"##,
    );
    assert!(
        out.contains("send_with_options(&self.http_async, req, &options)"),
        "{out}"
    );
    assert!(!out.contains("send_with_refresh(&self.policy"), "{out}");
}

fn managed_out_for(json: &str) -> String {
    let s: Spec = serde_json::from_str(json).unwrap();
    let tm = build_type_map(&s);
    let managed =
        crate::domain::ManagedAuth::new("/etc/ca/ca.crt", [crate::domain::FileBearerScheme::Https])
            .unwrap();
    emit_with(&operations::build(&s), &tm, None, Some(&managed))
}

fn render_for_target(json: &str) -> String {
    let s: Spec = serde_json::from_str(json).unwrap();
    let tm = build_type_map(&s);
    emit_for_target(&operations::build(&s), &tm, None, None)
}

#[test]
fn the_target_client_names_the_transport_response_once() {
    let ndjson = r##"{"paths":{"/logs":{"post":{"operationId":"uploadLogs","requestBody":{"required":true,"content":{"application/x-ndjson":{"schema":{"type":"object"}}}},"responses":{"200":{"description":"ok","content":{"application/x-ndjson":{"schema":{"type":"string"}}}}}}}}}"##;
    let ping = r##"{"paths":{"/ping":{"get":{"operationId":"ping","responses":{"200":{"description":"ok"}}}}}}"##;
    for (name, json) in [("typed", GET_TASK_SPEC), ("ndjson", ndjson), ("ping", ping)] {
        let out = render_for_target(json);
        assert_eq!(
            out.matches("reqwest::blocking::Response").count(),
            2,
            "{name}: {out}"
        );
        assert!(out.contains("enum ClientResponse {"), "{name}: {out}");
        assert!(
            out.contains("impl std::io::Read for ClientResponse {"),
            "{name}: {out}"
        );
        assert!(
            out.contains("-> ClientResult<ClientResponse> {"),
            "{name}: {out}"
        );
        assert!(
            out.contains("result.map(ClientResponse::new)"),
            "{name}: {out}"
        );
        assert!(!out.contains("req.send()?"), "{name}: {out}");
        if name == "ndjson" {
            assert!(out.contains("BufReader<ClientResponse>"), "{out}");
        }
    }
}

#[test]
fn the_legacy_client_has_one_client_response_type() {
    let ndjson = r##"{"paths":{"/logs":{"post":{"operationId":"uploadLogs","requestBody":{"required":true,"content":{"application/x-ndjson":{"schema":{"type":"object"}}}},"responses":{"200":{"description":"ok","content":{"application/x-ndjson":{"schema":{"type":"string"}}}}}}}}}"##;
    let ping = r##"{"paths":{"/ping":{"get":{"operationId":"ping","responses":{"200":{"description":"ok"}}}}}}"##;
    for (name, json) in [("typed", GET_TASK_SPEC), ("ndjson", ndjson), ("ping", ping)] {
        let out = render_spec(json);
        assert_eq!(
            out.matches("reqwest::blocking::Response").count(),
            2,
            "{name}: {out}"
        );
        assert!(out.contains("enum ClientResponse {"), "{name}: {out}");
    }
}

#[test]
fn the_target_client_has_the_same_methods_as_the_legacy_client() {
    let target = render_for_target(GET_TASK_SPEC);
    let legacy = render_spec(GET_TASK_SPEC);
    for needle in [
        "pub enum GetTaskError {",
        "-> ApiResult<Task, GetTaskError> {",
    ] {
        assert!(target.contains(needle), "target: {target}");
        assert!(legacy.contains(needle), "legacy: {legacy}");
    }
}

#[test]
fn send_with_options_uses_the_async_client_and_a_timeout() {
    let out = render_for_target(GET_TASK_SPEC);
    assert!(
        out.contains("fn send_with_options(http: &reqwest::Client,"),
        "{out}"
    );
    assert!(out.contains("tokio::time::timeout"), "{out}");
    let body = &out[out
        .find("fn send_with_options(")
        .expect("send_with_options")..];
    let body = &body[..body.find("fn send_blocking(").expect("send_blocking")];
    assert!(!body.contains("std::thread::spawn"), "{body}");
}

#[test]
fn streamed_body_keeps_the_thread_path() {
    let out = render_for_target(GET_TASK_SPEC);
    let at = out.find("fn send_blocking(").expect("send_blocking");
    assert!(out[at..].contains("std::thread::spawn"), "{out}");
}

#[test]
fn client_response_has_blocking_and_async_forms() {
    let out = render_for_target(GET_TASK_SPEC);
    assert!(
        out.contains("Blocking(reqwest::blocking::Response)"),
        "{out}"
    );
    assert!(out.contains("Async {"), "{out}");
}

const NDJSON_UPLOAD_SPEC: &str = r##"{"paths":{"/items":{"post":{"operationId":"uploadItems","requestBody":{"required":true,"content":{"application/x-ndjson":{"schema":{"type":"object"}}}},"responses":{"204":{"description":"stored"}}}}},"components":{"schemas":{}}}"##;

#[test]
fn the_target_ndjson_upload_has_a_twin_and_streams_the_body() {
    let out = render_for_target(NDJSON_UPLOAD_SPEC);
    for needle in [
        "pub fn upload_items(&self, body: impl Iterator",
        "pub fn upload_items_with(&self, body: impl Iterator",
        "options: CallOptions",
        "self.upload_items_with(body, CallOptions::default())",
        "send_ndjson(&self.http_async, req, NdjsonBodyReader::new(body), &options)",
        "fn send_ndjson<R: std::io::Read + Send + 'static>(",
        "fn execute_async(",
        "reqwest::Body::wrap_stream",
        "futures_util::stream::poll_fn",
    ] {
        assert!(out.contains(needle), "missing {needle}: {out}");
    }
    assert!(
        !out.contains("reqwest::blocking::Body::new(NdjsonBodyReader"),
        "{out}"
    );
    assert!(!out.contains("UPLOAD_ITEMS_RETRY_CLASS"), "{out}");
}

#[test]
fn the_target_client_without_an_ndjson_upload_has_no_stream_helper() {
    let response_only = r##"{"paths":{"/items":{"get":{"operationId":"listItems","responses":{"200":{"description":"ok","content":{"application/x-ndjson":{"schema":{"type":"object"}}}}}}}},"components":{"schemas":{}}}"##;
    for json in [GET_TASK_SPEC, response_only] {
        let out = render_for_target(json);
        assert!(!out.contains("wrap_stream"), "{out}");
        assert!(!out.contains("futures_util"), "{out}");
        assert!(!out.contains("fn send_ndjson"), "{out}");
        assert!(out.contains("fn execute_async("), "{out}");
    }
}

#[test]
fn the_legacy_ndjson_upload_keeps_the_blocking_body() {
    let out = render_spec(NDJSON_UPLOAD_SPEC);
    assert!(
        out.contains(".body(reqwest::blocking::Body::new(NdjsonBodyReader::new(body)));"),
        "{out}"
    );
    // The legacy `send_with_options` now calls `execute_async` (desk decision,
    // faberline/aw#865), so that needle is not absent here. The plain text
    // `send_ndjson` stays out of the check: it is in a doc comment of `SEND_ASYNC`
    // that both outputs emit. Only the helper function is absent from the legacy output.
    for absent in ["fn send_ndjson(", "wrap_stream", "upload_items_with"] {
        assert!(!out.contains(absent), "legacy has {absent}: {out}");
    }
}

#[test]
fn the_legacy_client_uses_the_async_send_with_a_timeout() {
    let out = render_spec(GET_TASK_SPEC);
    assert!(
        out.contains("fn send_with_options(http: &reqwest::Client,"),
        "{out}"
    );
    assert!(out.contains("tokio::time::timeout"), "{out}");
    let body = &out[out
        .find("fn send_with_options(")
        .expect("send_with_options")..];
    let body = &body[..body.find("fn send_blocking(").expect("send_blocking")];
    assert!(!body.contains("std::thread::spawn"), "{body}");
}

#[test]
fn the_legacy_client_keeps_the_thread_path_for_a_streamed_body() {
    let out = render_spec(GET_TASK_SPEC);
    let at = out.find("fn send_blocking(").expect("send_blocking");
    assert!(out[at..].contains("std::thread::spawn"), "{out}");
}

#[test]
fn the_legacy_and_target_clients_share_the_send_text() {
    let legacy = render_spec(GET_TASK_SPEC);
    let target = render_for_target(GET_TASK_SPEC);
    let slice = |out: &str| -> String {
        let start = out
            .find("fn send_with_options(")
            .expect("send_with_options");
        let end = out.find("fn send_blocking(").expect("send_blocking");
        out[start..end].to_string()
    };
    assert_eq!(
        slice(&legacy),
        slice(&target),
        "legacy:\n{legacy}\ntarget:\n{target}"
    );
}

const KEYED_SPEC: &str = r##"{"paths":{
  "/thing":{"get":{"operationId":"getThing","x-retry-class":"safe-read","responses":{"200":{"description":"ok"}}}},
  "/thing/create":{"post":{"operationId":"postThing","x-retry-class":"idempotency-key","responses":{"200":{"description":"ok"}}}}
}}"##;

#[test]
fn an_idempotency_key_operation_emits_the_default_key_helper() {
    let out = render_spec(KEYED_SPEC);
    assert!(out.contains("fn new_idempotency_key() -> String"), "{out}");
    assert!(
        out.contains("fn with_idempotency_key(req: reqwest::blocking::RequestBuilder, options: &CallOptions)"),
        "{out}"
    );
    assert!(out.contains("set_sensitive(true)"), "{out}");
    assert!(
        out.contains("pub idempotency_key: Option<String>,"),
        "{out}"
    );
    assert_eq!(
        out.matches("req = with_idempotency_key(req, &options);")
            .count(),
        1,
        "{out}"
    );
}

#[test]
fn a_document_without_an_idempotency_key_operation_has_no_key_helper() {
    let out = render_spec(SAFE_READ_SPEC);
    assert!(!out.contains("with_idempotency_key"), "{out}");
    assert!(!out.contains("new_idempotency_key"), "{out}");
    assert!(
        out.contains("pub idempotency_key: Option<String>,"),
        "{out}"
    );
}

#[test]
fn the_default_key_is_set_after_the_token_headers_and_before_the_send() {
    let out = file_bearer_out(KEYED_SPEC);
    let method = &out[out
        .find("fn post_thing_with(")
        .expect("post_thing_with method")..];
    let headers = method
        .find("req = req.headers(request_headers);")
        .expect("token headers");
    let key = method
        .find("req = with_idempotency_key(req, &options);")
        .expect("default key");
    let slot = method.find("acquire_slot_with(").expect("admission slot");
    assert!(headers < key, "{method}");
    assert!(key < slot, "{method}");
}

#[test]
fn the_target_client_sets_the_default_key_on_the_same_request() {
    let out = render_for_target(KEYED_SPEC);
    assert_eq!(
        out.matches("req = with_idempotency_key(req, &options);")
            .count(),
        1,
        "{out}"
    );
    assert!(
        out.contains("fn with_idempotency_key(req: reqwest::blocking::RequestBuilder"),
        "{out}"
    );
}

#[test]
fn the_call_options_literals_name_the_key_field() {
    let refresh = file_bearer_out(KEYED_SPEC);
    assert!(
        refresh.contains(
            "CallOptions { deadline: left, cancel: options.cancel.clone(), idempotency_key: None }"
        ),
        "{refresh}"
    );
    let out = render_spec(KEYED_SPEC);
    assert!(out.contains("idempotency_key: None },"), "{out}");
}
