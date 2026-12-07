//! Rust emitter: read an OpenAPI 3.0/3.1/3.2 document and emit serde models
//! plus a typed client. The client sends on an async `reqwest` client inside a
//! current-thread `tokio` runtime, and keeps the blocking client for streamed bodies.
//!
//! Pipeline: parse → `models.rs` (serde struct/alias per component schema) +
//! `client.rs` (one `Client` method per operation) + `mod.rs`.
//!
//! OpenAPI 3.2 `query` operations (HTTP QUERY, RFC 10008) emit a client
//! method that dispatches via
//! `reqwest::Method::from_bytes(b"QUERY")` — `reqwest::blocking::Client` has
//! no dedicated `.query()` verb method (that name is the querystring
//! builder). `Client::with_post_fallback(true)` flips that dispatch to
//! `POST` against the operation's documented twin path at request time.

pub mod client_emit;
pub mod models_emit;
pub mod rsmap;
pub mod server_emit;

use crate::domain::ir::names::{to_pascal, NameRegistry};
use crate::domain::ir::openapi::Spec;
use crate::domain::ir::operations;
use crate::domain::ir::TypeMap;
use crate::domain::{
    FileBearerAuth, GenOptions, GeneratedFile, GeneratedOutput, ManagedAuth, RustTarget,
};

use super::SpecParseError;

/// Pure Rust generation: spec JSON text → in-memory files. No filesystem access.
pub fn generate(spec_json: &str, opts: &GenOptions) -> Result<GeneratedOutput, SpecParseError> {
    generate_impl(spec_json, opts, None, None, None)
}

pub fn generate_with_file_bearer_auth(
    spec_json: &str,
    opts: &GenOptions,
    auth: &FileBearerAuth,
) -> Result<GeneratedOutput, SpecParseError> {
    generate_impl(spec_json, opts, None, Some(auth), None)
}

pub fn generate_with_managed_auth(
    spec_json: &str,
    opts: &GenOptions,
    auth: &ManagedAuth,
) -> Result<GeneratedOutput, SpecParseError> {
    generate_impl(spec_json, opts, None, None, Some(auth))
}

/// Profile-aware Rust generation used by the public target-profile API.
pub fn generate_for_target(
    spec_json: &str,
    opts: &GenOptions,
    target: RustTarget,
) -> Result<GeneratedOutput, SpecParseError> {
    generate_impl(spec_json, opts, Some(target), None, None)
}

pub fn generate_for_target_with_file_bearer_auth(
    spec_json: &str,
    opts: &GenOptions,
    target: RustTarget,
    auth: &FileBearerAuth,
) -> Result<GeneratedOutput, SpecParseError> {
    generate_impl(spec_json, opts, Some(target), Some(auth), None)
}

pub fn generate_for_target_with_managed_auth(
    spec_json: &str,
    opts: &GenOptions,
    target: RustTarget,
    auth: &ManagedAuth,
) -> Result<GeneratedOutput, SpecParseError> {
    generate_impl(spec_json, opts, Some(target), None, Some(auth))
}

/// Top-level names that the generated `client.rs` and `server.rs` define
/// themselves, or import explicitly or use as private items in `client.rs`.
/// A component schema may not use one of them.
const RESERVED_TYPE_NAMES: &[&str] = &[
    "AdmissionState",
    "ApiError",
    "ApiResult",
    "Arc",
    "Client",
    "ClientError",
    "ClientResult",
    "Condvar",
    "Duration",
    "Instant",
    "Mutex",
    "NdjsonBodyReader",
    "NdjsonRecords",
    "PrivateTrust",
    "SlotGuard",
    "TransportPolicy",
];

fn generate_impl(
    spec_json: &str,
    opts: &GenOptions,
    target: Option<RustTarget>,
    auth: Option<&FileBearerAuth>,
    managed: Option<&ManagedAuth>,
) -> Result<GeneratedOutput, SpecParseError> {
    let spec: Spec = serde_json::from_str(spec_json).map_err(SpecParseError::new)?;
    // Every Rust output defines `ClientResponse` in `client.rs`, so a schema of
    // that name gets the suffix in both outputs.
    let extra: &[&str] = &["ClientResponse"];
    let tm = build_rust_type_map_reserving(&spec, extra);
    let ops = operations::build(&spec);

    let mut files = Vec::new();
    let mut warnings = Vec::new();
    if opts.emit_types() {
        let (contents, model_warnings) =
            models_emit::emit_with_warnings(&spec, &tm, target.unwrap_or(RustTarget::Rust2021));
        warnings = model_warnings;
        files.push(GeneratedFile {
            rel_path: "models.rs".to_string(),
            contents,
        });
    }
    if opts.emit_client() {
        files.push(GeneratedFile {
            rel_path: "client.rs".to_string(),
            contents: if target.is_some() {
                client_emit::emit_for_target(&ops, &tm, auth, managed)
            } else {
                client_emit::emit_with(&ops, &tm, auth, managed)
            },
        });
    }
    if opts.emit_server() {
        let (server, server_warnings) = server_emit::emit(&ops, &tm, opts.client_name());
        warnings.extend(server_warnings);
        files.push(GeneratedFile {
            rel_path: "server.rs".to_string(),
            contents: server,
        });
    }
    files.push(GeneratedFile {
        rel_path: "mod.rs".to_string(),
        contents: emit_mod(opts),
    });
    let mut out = match target {
        Some(target) => GeneratedOutput::for_target(files, crate::TargetProfile::Rust(target)),
        None => GeneratedOutput::legacy(files),
    };
    out.warnings = warnings;
    Ok(out)
}

/// Like `build_type_map`, but a component whose PascalCase name is in
/// `RESERVED_TYPE_NAMES` gets the suffix `Schema` (`ApiError` -> `ApiErrorSchema`).
#[cfg(test)]
fn build_rust_type_map(spec: &Spec) -> TypeMap {
    build_rust_type_map_reserving(spec, &[])
}

/// Like `build_rust_type_map`, and a component whose PascalCase name is in
/// `extra` also gets the suffix `Schema`.
fn build_rust_type_map_reserving(spec: &Spec, extra: &[&str]) -> TypeMap {
    let reserved = |base: &str| RESERVED_TYPE_NAMES.contains(&base) || extra.contains(&base);
    let mut reg = NameRegistry::new();
    let mut names = std::collections::BTreeMap::new();
    // Pass 1: every component that is not reserved keeps its normal name.
    for key in spec.components.schemas.keys() {
        let base = to_pascal(key);
        if !reserved(base.as_str()) {
            names.insert(key.clone(), reg.unique(&base));
        }
    }
    // Pass 2: reserved components get the suffix. A clash with a name from
    // pass 1 (a component really named `ApiErrorSchema`) gets `_2` from the registry.
    for key in spec.components.schemas.keys() {
        let base = to_pascal(key);
        if reserved(base.as_str()) {
            names.insert(key.clone(), reg.unique(&format!("{base}Schema")));
        }
    }
    TypeMap { names }
}

fn emit_mod(opts: &GenOptions) -> String {
    let mut out = String::from(models_emit::HEADER);
    if opts.emit_types() {
        out.push_str("pub mod models;\n");
    }
    if opts.emit_client() {
        out.push_str("pub mod client;\n");
    }
    if opts.emit_server() {
        out.push_str("pub mod server;\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Lang;
    use std::path::PathBuf;

    const SPEC: &str = r##"{
      "openapi": "3.0.0",
      "info": { "title": "Mini", "version": "1.0.0" },
      "paths": {
        "/pets/{petId}": {
          "get": {
            "operationId": "getPetById",
            "parameters": [{ "name": "petId", "in": "path", "required": true, "schema": { "type": "integer" } }],
            "responses": { "200": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Pet" } } } } }
          }
        }
      },
      "components": { "schemas": {
        "Pet": { "type": "object", "properties": { "id": { "type": "integer" }, "name": { "type": "string" }, "type": { "type": "string" } }, "required": ["id", "name"] }
      } }
    }"##;

    /// OpenAPI 3.2 fixture: a `query` operation (RFC 10008 HTTP QUERY) with a
    /// sibling `post` twin on the same path — the default POST-twin fallback
    /// convention (epic #1296).
    const SPEC_32_QUERY: &str = r##"{
      "openapi": "3.2.0",
      "info": { "title": "Mini", "version": "1.0.0" },
      "paths": {
        "/pets": {
          "query": {
            "operationId": "searchPets",
            "requestBody": { "required": true, "content": { "application/json": { "schema": { "type": "object" } } } },
            "responses": { "200": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Pet" } } } } }
          },
          "post": {
            "operationId": "createPet",
            "requestBody": { "required": true, "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Pet" } } } },
            "responses": { "201": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Pet" } } } } }
          }
        }
      },
      "components": { "schemas": {
        "Pet": { "type": "object", "properties": { "id": { "type": "integer" }, "name": { "type": "string" } }, "required": ["id", "name"] }
      } }
    }"##;

    fn opts() -> GenOptions {
        GenOptions::new(Lang::Rust, PathBuf::new(), PathBuf::new(), "Client")
    }

    fn file<'a>(out: &'a GeneratedOutput, name: &str) -> &'a str {
        out.files
            .iter()
            .find(|f| f.rel_path == name)
            .unwrap()
            .contents
            .as_str()
    }

    #[test]
    fn emits_models_client_mod() {
        let out = generate(SPEC, &opts()).unwrap();
        let names: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(names, vec!["models.rs", "client.rs", "mod.rs"]);
    }

    #[test]
    fn serde_struct_typed_with_rename_and_skip() {
        let out = generate(SPEC, &opts()).unwrap();
        let models = file(&out, "models.rs");
        assert!(models.contains("use serde::{Deserialize, Serialize};"));
        assert!(models.contains("#[derive(Debug, Clone, Serialize, Deserialize)]"));
        assert!(models.contains("pub struct Pet {"));
        assert!(models.contains("    pub id: i64,\n"));
        assert!(models.contains("    pub name: String,\n"));
        // `type` is a keyword → renamed field + serde rename, and it is optional.
        assert!(models.contains("#[serde(rename = \"type\")]"));
        assert!(models.contains("pub type_: Option<String>,"));
    }

    #[test]
    fn reqwest_client_method_typed() {
        let out = generate(SPEC, &opts()).unwrap();
        let client = file(&out, "client.rs");
        assert!(client.contains("pub struct TransportPolicy"));
        assert!(client.contains("const DEFAULT_MAX_CONNECTIONS: usize = 128;"));
        assert!(client.contains("const DEFAULT_MAX_KEEPALIVE_CONNECTIONS: usize = 16;"));
        assert!(client.contains("pub enum ClientError"));
        assert!(client.contains("impl fmt::Display for ClientError"));
        assert!(client.contains("impl std::error::Error for ClientError"));
        assert!(client.contains("fn acquire_slot(&self) -> ClientResult<SlotGuard>"));
        assert!(client.contains("http: reqwest::blocking::Client,"));
        assert!(client.contains("pub fn get_pet_by_id(&self, pet_id: i64) -> ClientResult<Pet> {"));
        assert!(client.contains("let url = format!(\"{}/pets/{}\", self.base_url, pet_id);"));
        assert!(client.contains("self.http.get(url)"));
        assert!(client.contains("let _slot = self.acquire_slot_with(options.cancel.as_ref())?;"));
        assert!(client.contains("Ok(resp.json()?)"));
    }

    #[test]
    fn query_operation_uses_method_from_bytes_with_post_fallback_branch() {
        let out = generate(SPEC_32_QUERY, &opts()).unwrap();
        let client = file(&out, "client.rs");
        assert!(client.contains("use_post_fallback: bool,"));
        assert!(client
            .contains("pub fn with_post_fallback(mut self, use_post_fallback: bool) -> Self {"));
        assert!(client.contains("pub fn search_pets(&self, body:"));
        assert!(client.contains("let mut req = if self.use_post_fallback {"));
        assert!(client.contains("let twin_url = format!(\"{}/pets\", self.base_url);"));
        assert!(client.contains("self.http.post(twin_url)"));
        assert!(client.contains(
            "self.http.request(reqwest::Method::from_bytes(b\"QUERY\").expect(\"valid HTTP method\"), url)"
        ));
    }

    #[test]
    fn non_query_operation_keeps_direct_verb_dispatch() {
        let out = generate(SPEC, &opts()).unwrap();
        let client = file(&out, "client.rs");
        // `use_post_fallback` is always present on `Client` (shared runtime
        // surface), but a non-QUERY operation still dispatches directly.
        assert!(client.contains("use_post_fallback: bool,"));
        assert!(!client.contains("Method::from_bytes"));
        assert!(client.contains("self.http.get(url)"));
    }

    #[test]
    fn deterministic() {
        let a = generate(SPEC, &opts()).unwrap();
        let b = generate(SPEC, &opts()).unwrap();
        for (fa, fb) in a.files.iter().zip(b.files.iter()) {
            assert_eq!(fa.contents, fb.contents);
        }
    }

    #[test]
    fn emits_string_enum_component_model() {
        const SPEC_ENUM: &str = r##"{
          "openapi": "3.0.0",
          "info": { "title": "Mini", "version": "1.0.0" },
          "paths": {},
          "components": { "schemas": {
            "Status": { "type": "string", "enum": ["active", "inactive"] },
            "Item": {
              "type": "object",
              "properties": {
                "id": { "type": "integer" },
                "status": { "$ref": "#/components/schemas/Status" }
              },
              "required": ["id", "status"]
            }
          } }
        }"##;
        let out = generate(SPEC_ENUM, &opts()).unwrap();
        let models = file(&out, "models.rs");
        assert!(models.contains("#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]"));
        assert!(models.contains("pub enum Status {"));
        assert!(models.contains("    #[serde(rename = \"active\")]\n    Active,"));
        assert!(models.contains("    #[serde(rename = \"inactive\")]\n    Inactive,"));
        assert!(models.contains("pub struct Item {"));
        assert!(models.contains("    pub status: Status,"));
    }

    #[test]
    fn server_mode_emits_models_server_and_mod() {
        let opts = opts().with_emit_server(true).with_emit_client(false);
        let out = generate(SPEC, &opts).unwrap();
        let names: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(names, vec!["models.rs", "server.rs", "mod.rs"]);

        let mod_rs = file(&out, "mod.rs");
        assert!(mod_rs.contains("pub mod models;"));
        assert!(mod_rs.contains("pub mod server;"));
        assert!(!mod_rs.contains("pub mod client;"));

        let server = file(&out, "server.rs");
        assert!(server.starts_with("// Code generated by openapi-codegen. DO NOT EDIT.\n"));
    }

    #[test]
    fn server_mode_off_by_default_keeps_client_files() {
        let opts = opts();
        assert!(!opts.emit_server());
        let out = generate(SPEC, &opts).unwrap();
        let names: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(names, vec!["models.rs", "client.rs", "mod.rs"]);
        assert!(!names.contains(&"server.rs"));
        assert!(!file(&out, "mod.rs").contains("pub mod server;"));
    }

    #[test]
    fn server_mode_with_client_emits_both() {
        let opts = opts().with_emit_server(true);
        let out = generate(SPEC, &opts).unwrap();
        let names: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(names, vec!["models.rs", "client.rs", "server.rs", "mod.rs"]);
    }

    #[test]
    fn server_flag_is_ignored_for_other_languages() {
        for lang in [Lang::Ts, Lang::Py] {
            let plain = GenOptions::new(lang, PathBuf::new(), PathBuf::new(), "Client");
            let flagged = plain.clone().with_emit_server(true);
            let a = crate::application::generate(SPEC, &plain).unwrap();
            let b = crate::application::generate(SPEC, &flagged).unwrap();
            let names_a: Vec<&str> = a.files.iter().map(|f| f.rel_path.as_str()).collect();
            let names_b: Vec<&str> = b.files.iter().map(|f| f.rel_path.as_str()).collect();
            assert_eq!(names_a, names_b);
            assert!(!names_b.contains(&"server.rs"));
            for (fa, fb) in a.files.iter().zip(b.files.iter()) {
                assert_eq!(fa.contents, fb.contents);
            }
        }
    }

    /// Component `ApiError` collides with the `ApiError<E>` enum that `client.rs` defines.
    const SPEC_API_ERROR: &str = r##"{
      "openapi": "3.0.0",
      "info": { "title": "Mini", "version": "1.0.0" },
      "paths": {
        "/tasks/{id}": {
          "get": {
            "operationId": "getTask",
            "parameters": [{ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }],
            "responses": {
              "200": { "description": "ok", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Task" } } } },
              "404": { "description": "gone", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/ApiError" } } } }
            }
          }
        }
      },
      "components": { "schemas": {
        "Task": { "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] },
        "ApiError": { "type": "object", "properties": { "message": { "type": "string" } }, "required": ["message"] }
      } }
    }"##;

    /// A spec whose only paths are empty and whose components are one object each, named `keys`.
    fn object_components_spec(keys: &[&str]) -> String {
        let schemas: Vec<String> = keys
            .iter()
            .map(|k| {
                format!(
                    r#""{k}": {{ "type": "object", "properties": {{ "a": {{ "type": "string" }} }}, "required": ["a"] }}"#
                )
            })
            .collect();
        format!(
            r#"{{ "openapi": "3.0.0", "info": {{ "title": "Mini", "version": "1.0.0" }}, "paths": {{}}, "components": {{ "schemas": {{ {} }} }} }}"#,
            schemas.join(", ")
        )
    }

    #[test]
    fn component_named_api_error_gets_the_schema_suffix() {
        let out = generate(SPEC_API_ERROR, &opts()).unwrap();
        let models = file(&out, "models.rs");
        let client = file(&out, "client.rs");
        assert!(
            models.contains("pub struct ApiErrorSchema {"),
            "models.rs:\n{models}"
        );
        assert!(
            !models.contains("pub struct ApiError {"),
            "models.rs:\n{models}"
        );
        // The runtime enum keeps its name.
        assert!(
            client.contains("pub enum ApiError<E> {"),
            "client.rs:\n{client}"
        );
        // The 404 payload is the component type, under its suffixed name.
        assert!(
            client.contains("Status404(ApiErrorSchema)"),
            "client.rs:\n{client}"
        );
        assert!(
            !client.contains("Status404(ApiError)"),
            "client.rs:\n{client}"
        );
    }

    #[test]
    fn every_reserved_name_gets_the_schema_suffix() {
        let spec = object_components_spec(RESERVED_TYPE_NAMES);
        let out = generate(&spec, &opts()).unwrap();
        let models = file(&out, "models.rs");
        for n in RESERVED_TYPE_NAMES {
            assert!(
                models.contains(&format!("pub struct {n}Schema {{")),
                "{n}: models.rs:\n{models}"
            );
            assert!(
                !models.contains(&format!("pub struct {n} {{")),
                "{n}: models.rs:\n{models}"
            );
        }
    }

    #[test]
    fn client_imports_and_private_items_are_reserved() {
        // Explicit `use` imports and private items that `client.rs` defines
        // at top level. A component of the same name would shadow or clash.
        let names = [
            "AdmissionState",
            "Arc",
            "Condvar",
            "Duration",
            "Instant",
            "Mutex",
            "NdjsonBodyReader",
            "SlotGuard",
        ];
        let spec = object_components_spec(&names);
        let out = generate(&spec, &opts()).unwrap();
        let models = file(&out, "models.rs");
        for n in names {
            assert!(
                models.contains(&format!("pub struct {n}Schema {{")),
                "{n}: models.rs:\n{models}"
            );
            assert!(
                !models.contains(&format!("pub struct {n} {{")),
                "{n}: models.rs:\n{models}"
            );
        }
    }

    #[test]
    fn schema_suffix_does_not_depend_on_component_order() {
        let spec = object_components_spec(&["ApiError", "ApiErrorSchema"]);
        let out = generate(&spec, &opts()).unwrap();
        let models = file(&out, "models.rs");
        assert!(
            models.contains("pub struct ApiErrorSchema {"),
            "models.rs:\n{models}"
        );
        assert!(
            models.contains("pub struct ApiErrorSchema_2 {"),
            "models.rs:\n{models}"
        );
        assert!(
            !models.contains("pub struct ApiError {"),
            "models.rs:\n{models}"
        );
    }

    #[test]
    fn spec_without_a_reserved_name_is_unchanged() {
        for json in [SPEC, SPEC_32_QUERY] {
            let spec: Spec = serde_json::from_str(json).unwrap();
            let old = crate::domain::ir::build_type_map(&spec);
            let new = build_rust_type_map(&spec);
            assert_eq!(old.names, new.names);
        }
        let out = generate(SPEC, &opts()).unwrap();
        assert!(file(&out, "models.rs").contains("pub struct Pet {"));
    }

    #[test]
    fn a_model_named_client_response_gets_the_schema_suffix_in_every_output() {
        let spec = object_components_spec(&["ClientResponse"]);
        for target in [RustTarget::Rust2021, RustTarget::Rust2024] {
            let out = generate_for_target(&spec, &opts(), target).unwrap();
            let models = file(&out, "models.rs");
            assert!(
                models.contains("pub struct ClientResponseSchema {"),
                "{target:?}: models.rs:\n{models}"
            );
            assert!(
                !models.contains("pub struct ClientResponse {"),
                "{target:?}: models.rs:\n{models}"
            );
        }
        let out = generate(&spec, &opts()).unwrap();
        let models = file(&out, "models.rs");
        assert!(
            models.contains("pub struct ClientResponseSchema {"),
            "{models}"
        );
        assert!(!models.contains("pub struct ClientResponse {"), "{models}");
    }

    #[test]
    fn the_target_client_file_has_one_response_definition() {
        let out = generate_for_target(SPEC, &opts(), RustTarget::Rust2021).unwrap();
        let client = file(&out, "client.rs");
        assert!(client.contains("enum ClientResponse {"), "{client}");
        assert_eq!(
            client.matches("reqwest::blocking::Response").count(),
            2,
            "{client}"
        );
        let legacy = generate(SPEC, &opts()).unwrap();
        let legacy_client = file(&legacy, "client.rs");
        assert!(
            legacy_client.contains("enum ClientResponse {"),
            "{legacy_client}"
        );
        assert_eq!(
            legacy_client.matches("reqwest::blocking::Response").count(),
            2,
            "{legacy_client}"
        );
    }
}
