use super::literal::esc;
use crate::domain::emit::py::pymap;
use crate::domain::ir::names::{to_snake, NameRegistry};
use crate::domain::ir::openapi::RefOr;
use crate::domain::ir::operations::{MediaKind, OperationIR, ParamIR, RetryClassIR};
use crate::domain::ir::typemap::TypeMap;
use crate::domain::PythonTarget;

fn fn_name(ir: &OperationIR) -> String {
    match &ir.operation_id {
        Some(id) if !id.trim().is_empty() => to_snake(id),
        _ => to_snake(&format!(
            "{}_{}",
            ir.method,
            ir.path.replace(['/', '{', '}'], "_")
        )),
    }
}

/// `(python_param, type, required)` for a parameter.
fn param_ann(p: &ParamIR, tm: &TypeMap, target: Option<PythonTarget>) -> (String, String, bool) {
    let ty = p
        .schema
        .as_ref()
        .map(|s| pymap::type_expr(s, tm, target))
        .unwrap_or_else(|| "str".to_string());
    (to_snake(&p.name), ty, p.required)
}

pub(super) fn emit_method(
    ir: &OperationIR,
    tm: &TypeMap,
    reg: &mut NameRegistry,
    is_async: bool,
    target: Option<PythonTarget>,
    file_bearer_auth: bool,
    managed: bool,
) -> String {
    let name = reg.unique(&fn_name(ir));

    // Signature parameters in a stable order: path, query, header, body.
    let mut sig: Vec<String> = Vec::new();
    let path_anns: Vec<(String, String, bool)> = ir
        .path_params
        .iter()
        .map(|p| param_ann(p, tm, target))
        .collect();
    let query_anns: Vec<(String, String, bool)> = ir
        .query_params
        .iter()
        .map(|p| param_ann(p, tm, target))
        .collect();
    let header_anns: Vec<(String, String, bool)> = ir
        .header_params
        .iter()
        .map(|p| param_ann(p, tm, target))
        .collect();

    for (n, t, _) in &path_anns {
        sig.push(format!("{n}: {t}")); // path params are always required
    }
    for (n, t, req) in query_anns.iter().chain(header_anns.iter()) {
        if *req {
            sig.push(format!("{n}: {t}"));
        } else {
            sig.push(format!("{n}: {} = None", pymap::optional(t, target)));
        }
    }
    let body_ty = ir
        .body
        .as_ref()
        .filter(|b| b.media_kind == MediaKind::Json)
        .map(|b| pymap::type_expr(&b.schema, tm, target));
    // An NDJSON body is an iterable of records, streamed one line each.
    let body_sig_ty = match ir
        .body
        .as_ref()
        .filter(|b| b.media_kind == MediaKind::Ndjson)
    {
        Some(b) => {
            let item = pymap::type_expr(&b.schema, tm, target);
            Some(if is_async {
                format!("AsyncIterable[{item}] | Iterable[{item}]")
            } else {
                format!("Iterable[{item}]")
            })
        }
        None => body_ty.clone(),
    };
    if let Some(ty) = &body_sig_ty {
        let required = ir.body.as_ref().map(|b| b.required).unwrap_or(false);
        if required {
            sig.push(format!("body: {ty}"));
        } else {
            sig.push(format!("body: {} = None", pymap::optional(ty, target)));
        }
    }

    // A non-NDJSON call takes a deadline; an async call also takes a cancel event.
    if !is_ndjson(ir) {
        sig.push(format!(
            "timeout: {} = None",
            pymap::optional("float", target)
        ));
        if is_async {
            sig.push(format!(
                "cancel_event: {} = None",
                pymap::optional("asyncio.Event", target)
            ));
        }
    }

    let (ret_ann, ret_stmt) = response(ir, tm, target, is_async);
    let sig_str = if sig.is_empty() {
        String::new()
    } else {
        format!(", *, {}", sig.join(", "))
    };

    let async_prefix = if is_async { "async " } else { "" };
    let mut m = format!("    {async_prefix}def {name}(self{sig_str}) -> {ret_ann}:\n");

    // Path with python param names substituted into the f-string.
    let mut path = ir.path.clone();
    for (p, (snake, ..)) in ir.path_params.iter().zip(&path_anns) {
        path = path.replace(&format!("{{{}}}", p.name), &format!("{{{snake}}}"));
    }
    m.push_str(&format!("        _path = f\"{path}\"\n"));

    // Epic #1296 POST-twin fallback: a `QUERY` operation always carries a
    // twin path (`x-post-twin` override, else its own path); at call time,
    // `self._use_post_fallback` picks POST + twin path over HTTP QUERY.
    let twin = ir.post_twin_path.as_ref().map(|twin_path| {
        let mut twin_path = twin_path.clone();
        for (p, (snake, ..)) in ir.path_params.iter().zip(&path_anns) {
            twin_path = twin_path.replace(&format!("{{{}}}", p.name), &format!("{{{snake}}}"));
        }
        twin_path
    });

    m.push_str("        _params: dict[str, Any] = {}\n");
    for (p, (snake, _, req)) in ir.query_params.iter().zip(&query_anns) {
        if *req {
            m.push_str(&format!(
                "        _params[\"{}\"] = {snake}\n",
                esc(&p.name)
            ));
        } else {
            m.push_str(&format!(
                "        if {snake} is not None:\n            _params[\"{}\"] = {snake}\n",
                esc(&p.name)
            ));
        }
    }
    m.push_str("        _headers: dict[str, Any] = dict(self._default_headers)\n");
    for (p, (snake, _, req)) in ir.header_params.iter().zip(&header_anns) {
        if *req {
            m.push_str(&format!(
                "        _headers[\"{}\"] = {snake}\n",
                esc(&p.name)
            ));
        } else {
            m.push_str(&format!(
                "        if {snake} is not None:\n            _headers[\"{}\"] = {snake}\n",
                esc(&p.name)
            ));
        }
    }
    // The default key of one call. It is set before `_base_headers` is copied, so
    // that a 401 re-send keeps the same key.
    if ir.retry_class == RetryClassIR::IdempotencyKey && !is_ndjson(ir) {
        m.push_str("        _headers = _with_idempotency_key(_headers)\n");
    }
    // A retried call with a token source keeps the headers it was built with in
    // `_base_headers`. A 401 re-send builds fresh headers from them. `_auth_source`
    // is true when the token source returned a new dict, that is, when it has one.
    let auth_retry = (file_bearer_auth || managed)
        && retry_class_literal(ir.retry_class).is_some()
        && !is_ndjson(ir);
    if auth_retry {
        m.push_str("        _base_headers = _headers\n");
    }
    let src = if auth_retry {
        "_base_headers"
    } else {
        "_headers"
    };
    if file_bearer_auth {
        m.push_str(&format!(
            "        _headers = _file_bearer_headers(self._base_url, {src})\n"
        ));
    }
    if managed {
        m.push_str(&format!(
            "        _headers = _managed_headers(self._base_url, self._ca_path, {src})\n"
        ));
    }
    if auth_retry {
        m.push_str("        _auth_source = _headers is not _base_headers\n");
    }

    let json_arg = if body_ty.is_some() {
        m.push_str("        _json = body.model_dump(by_alias=True, exclude_none=True) if isinstance(body, BaseModel) else body\n");
        ", json=_json"
    } else {
        ""
    };

    let method_expr = match &twin {
        Some(twin_path) => {
            m.push_str("        if self._use_post_fallback:\n");
            m.push_str("            _method = \"POST\"\n");
            m.push_str(&format!("            _path = f\"{twin_path}\"\n"));
            m.push_str("        else:\n");
            m.push_str(&format!("            _method = \"{}\"\n", ir.http_method));
            "_method".to_string()
        }
        None => format!("\"{}\"", ir.http_method),
    };

    if is_ndjson(ir) {
        m.push_str(&stream_request(
            ir,
            tm,
            target,
            is_async,
            &method_expr,
            body_ty.is_some(),
        ));
        return m;
    }

    if let Some(class) = retry_class_literal(ir.retry_class) {
        if auth_retry {
            m.push_str(&auth_retry_loop(
                class,
                &method_expr,
                json_arg,
                is_async,
                managed,
                &ret_stmt,
            ));
            return m;
        }
        // A timeout ends the call with DeadlineExceededError. The retry loop sends
        // the request again only for a retryable failure. Each attempt gets the time
        // left before the deadline (`_timeout`), and the wait before a retry is
        // computed in the `except` block: it ends the call when it would pass the deadline.
        // A cancel ends the whole call: `_call` ends the send, the wait before a retry
        // checks `cancel_event`, and the sleep checks it again.
        let (send, pre_sleep, sleep) = if is_async {
            (
                format!("await _call(self._client.request({method_expr}, self._base_url + _path, params=_params, headers=_headers{json_arg}, timeout=_timeout), _timeout, cancel_event)"),
                "                if cancel_event is not None and cancel_event.is_set():\n                    raise CancelledError()\n".to_string(),
                "            await _async_sleep(self._retry, _delay)\n            if cancel_event is not None and cancel_event.is_set():\n                raise CancelledError()\n".to_string(),
            )
        } else {
            (
                format!("self._client.request({method_expr}, self._base_url + _path, params=_params, headers=_headers{json_arg}, timeout=_timeout)"),
                String::new(),
                "            _sync_sleep(self._retry, _delay)\n".to_string(),
            )
        };
        m.push_str(&format!(
            "        _attempts = _retry_attempts(self._retry, \"{class}\", _headers)\n"
        ));
        m.push_str("        _attempt = 0\n");
        m.push_str("        _deadline_at = _retry_deadline_at(self._retry, timeout)\n");
        m.push_str("        _timeout = timeout\n");
        m.push_str("        while True:\n");
        m.push_str("            _attempt += 1\n");
        m.push_str("            try:\n");
        m.push_str(&format!("                _resp = {send}\n"));
        m.push_str("                _resp.raise_for_status()\n");
        m.push_str("                break\n");
        m.push_str("            except Exception as _exc:\n");
        m.push_str("                if _is_timeout(_exc):\n");
        m.push_str("                    raise DeadlineExceededError(timeout) from _exc\n");
        m.push_str("                if _attempt >= _attempts or not _is_retryable(_exc):\n");
        m.push_str("                    raise\n");
        m.push_str(&pre_sleep);
        m.push_str("                _delay = _retry_wait(self._retry, _attempt, _exc, timeout, _deadline_at)\n");
        m.push_str(&sleep);
        m.push_str("            _timeout = _retry_timeout(timeout, _deadline_at, self._retry)\n");
        m.push_str(&format!("        {ret_stmt}\n"));
    } else {
        // A timeout ends the call with DeadlineExceededError; without a retry class the
        // request is sent once.
        // asyncio.CancelledError is a BaseException, so `except Exception` leaves a task cancel alone.
        if is_async {
            m.push_str(&format!(
                "        try:\n            _resp = await _call(self._client.request({method_expr}, self._base_url + _path, params=_params, headers=_headers{json_arg}, timeout=timeout), timeout, cancel_event)\n"
            ));
        } else {
            m.push_str(&format!(
                "        try:\n            _resp = self._client.request({method_expr}, self._base_url + _path, params=_params, headers=_headers{json_arg}, timeout=timeout)\n"
            ));
        }
        m.push_str("        except Exception as _exc:\n");
        m.push_str("            if _is_timeout(_exc):\n");
        m.push_str("                raise DeadlineExceededError(timeout) from _exc\n");
        m.push_str("            raise\n");
        m.push_str("        _resp.raise_for_status()\n");
        m.push_str(&format!("        {ret_stmt}\n"));
    }
    m
}

/// The retry loop of a classified call with a token source. After a 401 the call
/// is sent once more, with headers built again by the token source, when
/// `_retry_on_401` allows it and the call has a token source (`_auth_source`). The
/// re-send does not sleep and uses the time left before the deadline.
fn auth_retry_loop(
    class: &str,
    method_expr: &str,
    json_arg: &str,
    is_async: bool,
    managed: bool,
    ret_stmt: &str,
) -> String {
    let (send, cancel_401, pre_sleep, sleep) = if is_async {
        (
            format!("await _call(self._client.request({method_expr}, self._base_url + _path, params=_params, headers=_headers{json_arg}, timeout=_timeout), _timeout, cancel_event)"),
            "                    if cancel_event is not None and cancel_event.is_set():\n                        raise CancelledError()\n".to_string(),
            "                    if cancel_event is not None and cancel_event.is_set():\n                        raise CancelledError()\n".to_string(),
            "                    await _async_sleep(self._retry, _delay)\n                    if cancel_event is not None and cancel_event.is_set():\n                        raise CancelledError()\n".to_string(),
        )
    } else {
        (
            format!("self._client.request({method_expr}, self._base_url + _path, params=_params, headers=_headers{json_arg}, timeout=_timeout)"),
            String::new(),
            String::new(),
            "                    _sync_sleep(self._retry, _delay)\n".to_string(),
        )
    };
    let refresh = if managed {
        "_managed_headers(self._base_url, self._ca_path, _base_headers)"
    } else {
        "_file_bearer_headers(self._base_url, _base_headers)"
    };
    let mut out = String::new();
    out.push_str(&format!(
        "        _attempts = _retry_attempts(self._retry, \"{class}\", _headers)\n"
    ));
    out.push_str("        _attempt = 0\n");
    out.push_str("        _deadline_at = _auth_deadline_at(self._retry, timeout)\n");
    out.push_str("        _timeout = timeout\n");
    out.push_str("        _auth_retried = False\n");
    out.push_str("        while True:\n");
    out.push_str("            _attempt += 1\n");
    out.push_str("            try:\n");
    out.push_str(&format!("                _resp = {send}\n"));
    out.push_str("                _resp.raise_for_status()\n");
    out.push_str("                break\n");
    out.push_str("            except Exception as _exc:\n");
    out.push_str("                if _is_timeout(_exc):\n");
    out.push_str("                    raise DeadlineExceededError(timeout) from _exc\n");
    out.push_str(&format!(
        "                if _auth_source and not _auth_retried and _is_unauthorized(_exc) and _retry_on_401(\"{class}\", _headers):\n"
    ));
    out.push_str("                    _auth_retried = True\n");
    out.push_str("                    _auth_check(self._retry, timeout, _deadline_at)\n");
    out.push_str(&cancel_401);
    out.push_str(&format!("                    _headers = {refresh}\n"));
    out.push_str("                else:\n");
    out.push_str("                    if _attempt >= _attempts or not _is_retryable(_exc):\n");
    out.push_str("                        raise\n");
    out.push_str(&pre_sleep);
    out.push_str("                    _delay = _retry_wait(self._retry, _attempt, _exc, timeout, _deadline_at)\n");
    out.push_str(&sleep);
    out.push_str("            _timeout = _auth_timeout(timeout, _deadline_at, self._retry)\n");
    out.push_str(&format!("        {ret_stmt}\n"));
    out
}

/// `(return annotation, return statement)` for the operation's response. An
/// NDJSON response is a generator, so it has no return statement.
fn response(
    ir: &OperationIR,
    tm: &TypeMap,
    target: Option<PythonTarget>,
    is_async: bool,
) -> (String, String) {
    match &ir.response {
        Some(resp) if resp.media_kind == MediaKind::Ndjson => {
            let item = pymap::type_expr(&resp.schema, tm, target);
            let ann = if is_async {
                format!("AsyncIterator[{item}]")
            } else {
                format!("Iterator[{item}]")
            };
            (ann, String::new())
        }
        Some(resp) if resp.media_kind == MediaKind::Json => match &resp.schema {
            RefOr::Ref(r) => match tm.resolve_ref(&r.reference) {
                Some(model) => (
                    model.clone(),
                    format!("return {model}.model_validate(_resp.json())"),
                ),
                None => ("Any".to_string(), "return _resp.json()".to_string()),
            },
            node @ RefOr::Item(_) => (
                pymap::type_expr(node, tm, target),
                "return _resp.json()".to_string(),
            ),
        },
        _ => ("None".to_string(), "return None".to_string()),
    }
}

/// The `x-retry-class` value that the generated retry loop checks. `None` means
/// the operation has no retry class, so the method keeps its single send.
fn retry_class_literal(class: RetryClassIR) -> Option<&'static str> {
    match class {
        RetryClassIR::SafeRead => Some("safe-read"),
        RetryClassIR::IdempotencyKey => Some("idempotency-key"),
        RetryClassIR::NonRetryable => Some("non-retryable"),
        RetryClassIR::Unclassified => None,
    }
}

/// True when the operation sends or receives NDJSON (the method then uses `client.stream`).
pub(super) fn is_ndjson(ir: &OperationIR) -> bool {
    ir.body
        .as_ref()
        .is_some_and(|b| b.media_kind == MediaKind::Ndjson)
        || ir
            .response
            .as_ref()
            .is_some_and(|r| r.media_kind == MediaKind::Ndjson)
}

/// Model class to validate each streamed record with, when the item schema is a known `$ref`.
fn item_model(schema: &RefOr<crate::domain::ir::openapi::Schema>, tm: &TypeMap) -> Option<String> {
    match schema {
        RefOr::Ref(r) => tm.resolve_ref(&r.reference),
        RefOr::Item(_) => None,
    }
}

/// The body of an NDJSON method: headers, then `client.stream` opened in a
/// `with` block, so closing the generator closes the stream.
fn stream_request(
    ir: &OperationIR,
    tm: &TypeMap,
    target: Option<PythonTarget>,
    is_async: bool,
    method_expr: &str,
    json_body: bool,
) -> String {
    let body_ndjson = ir
        .body
        .as_ref()
        .is_some_and(|b| b.media_kind == MediaKind::Ndjson);
    let body_required = ir.body.as_ref().is_some_and(|b| b.required);
    let resp_ndjson = ir
        .response
        .as_ref()
        .is_some_and(|r| r.media_kind == MediaKind::Ndjson);
    let aw = if is_async { "await " } else { "" };
    let mut m = String::new();

    if body_ndjson {
        m.push_str("        _headers[\"Content-Type\"] = \"application/x-ndjson\"\n");
    } else if json_body {
        m.push_str("        _headers[\"Content-Type\"] = \"application/json\"\n");
    }
    if resp_ndjson {
        m.push_str("        _headers[\"Accept\"] = \"application/x-ndjson\"\n");
    }
    let open = if is_async { "async with" } else { "with" };
    m.push_str(&format!(
        "        {open} self._client.stream({method_expr}, self._base_url + _path, params=_params, headers=_headers) as _stream:  # type: ignore[attr-defined]\n"
    ));

    if body_ndjson {
        // Lines of the record loop at the body's own indent (12 spaces inside `with`).
        let mut lines: Vec<&str> = Vec::new();
        if is_async {
            lines.extend([
                "if hasattr(body, \"__aiter__\"):",
                "    async for _item in body:",
                "        await _stream.send_data(_ndjson_line(_item))",
                "else:",
                "    for _item in body:",
                "        await _stream.send_data(_ndjson_line(_item))",
            ]);
        } else {
            lines.extend([
                "for _item in body:",
                "    _stream.send_data(_ndjson_line(_item))",
            ]);
        }
        if !body_required {
            m.push_str("            if body is not None:\n");
            for line in &lines {
                m.push_str(&format!("                {line}\n"));
            }
        } else {
            for line in &lines {
                m.push_str(&format!("            {line}\n"));
            }
        }
        m.push_str(&format!("            {aw}_stream.end_request()\n"));
    } else if json_body {
        m.push_str(&format!(
            "            {aw}_stream.send_json(_json, end_stream=True)\n"
        ));
    } else {
        m.push_str(&format!("            {aw}_stream.end_request()\n"));
    }

    match ir.response.as_ref() {
        Some(resp) if resp.media_kind == MediaKind::Ndjson => {
            let model = item_model(&resp.schema, tm).unwrap_or_else(|| "None".to_string());
            if is_async {
                m.push_str(&format!(
                    "            async for _rec in _ndjson_arecords(_stream, {model}):\n                yield _rec\n"
                ));
            } else {
                m.push_str(&format!(
                    "            yield from _ndjson_records(_stream, {model})\n"
                ));
            }
        }
        _ => {
            m.push_str(&format!(
                "            _resp = {aw}_stream.read_response()\n"
            ));
            m.push_str("            _resp.raise_for_status()\n");
            let (_, ret_stmt) = response(ir, tm, target, is_async);
            m.push_str(&format!("            {ret_stmt}\n"));
        }
    }
    m
}
