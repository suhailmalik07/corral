//! HTTP layer: routing, the pass-through proxy, the chat-completion rating pipeline, and the
//! sidecar-local `/metrics` and `/requests` endpoints.
//!
//! The router is built by [`app`] so integration tests can bind it on port 0; `main.rs` only wires
//! up tracing, the listen address and graceful shutdown.

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, request::Parts, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get},
    Router,
};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{json, Map, Value};
use std::{
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    budget::{Plan, ThinkingGuard},
    obs::{recent_requests_json, render_metrics, Observer},
    request_headers, response_headers,
    sse::{strip_tags, SseSanitizer},
    tools::{CallBuffer, ToolPolicy},
    upstream_url,
};

/// Request bodies are prompt JSON; 64 MiB is far above anything a chat request needs.
const MAX_BODY: usize = 64 * 1024 * 1024;

/// The retry nudge appended to `messages` when a thinking cap trips before any output is released.
const NUDGE: &str =
    "Stop analysing and answer now. At most a short reasoning pass, then produce the final answer.";

static REQ_SEQ: AtomicU64 = AtomicU64::new(1);

type Channel = tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>;
type Upstream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send + 'static>>;

#[derive(Clone)]
struct App {
    client: reqwest::Client,
    upstream: String,
}

/// The `id`/`model`/`object`/`created` metadata reused by synthetic chunks.
#[derive(Default)]
struct Meta {
    id: Option<String>,
    model: Option<String>,
    object: Option<String>,
    created: Option<i64>,
}

/// Build the sidecar router for a given engine base URL (e.g. `http://127.0.0.1:18090`).
pub fn app(upstream: String) -> Router {
    // No TLS and no decompression: the upstream is plain HTTP on loopback and bodies are forwarded
    // byte-for-byte, so Content-Encoding must keep matching the bytes.
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(90))
        .no_proxy()
        .build()
        .expect("failed to build HTTP client");
    let state = App { client, upstream };
    Router::new()
        .route("/metrics", get(metrics))
        .route("/requests", get(requests))
        .fallback(any(proxy))
        .with_state(state)
}

async fn metrics() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        render_metrics(),
    )
}

async fn requests(req: Request) -> Response {
    let mut limit = 50usize;
    if let Some(query) = req.uri().query() {
        for pair in query.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            if k == "limit" {
                match v.parse::<usize>() {
                    Ok(n) => limit = n,
                    Err(_) => {
                        return sidecar_error(
                            StatusCode::BAD_REQUEST,
                            "limit must be a non-negative integer",
                        );
                    }
                }
            }
        }
    }
    let body = recent_requests_json(limit);
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

async fn proxy(State(app): State<App>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let started = Instant::now();
    let id = request_id(&parts.headers);
    let client = client_kind(parts.headers.get(header::USER_AGENT));
    let method = parts.method.clone();
    let path = parts.uri.path().to_string();

    let body = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(e) => {
            return sidecar_error(StatusCode::PAYLOAD_TOO_LARGE, &format!("request body: {e}"))
        }
    };

    // Parse chat-completion bodies; every other body stays opaque bytes.
    let mut chat: Option<Value> = None;
    if method == Method::POST {
        if path == "/v1/chat/completions" {
            chat = serde_json::from_slice(&body).ok();
        } else if path == "/v1/completions" {
            if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                if v.get("max_tokens").is_some() {
                    chat = Some(v);
                }
            }
        }
    }

    if let Some(value) = chat {
        return chat_completion(app, parts, value, id, client, method, path).await;
    }

    passthrough_proxy(app, parts, body, id, client, method, path, started).await
}

/// Forward a non-chat request to the engine, streaming the response back with SSE tag stripping.
#[allow(clippy::too_many_arguments)]
async fn passthrough_proxy(
    app: App,
    parts: Parts,
    body: Bytes,
    id: String,
    client: &'static str,
    method: Method,
    path: String,
    started: Instant,
) -> Response {
    let mut headers = request_headers(&parts.headers);
    if let Ok(v) = HeaderValue::from_str(&id) {
        headers.insert("x-request-id", v);
    }

    let url = upstream_url(&app.upstream, &parts.uri);
    let mut builder = app.client.request(method.clone(), &url).headers(headers);
    if !body.is_empty() {
        builder = builder.body(body);
    }

    let upstream = match builder.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                request_id = %id, client = %client, method = %method, path = %path,
                error = %e, "upstream unreachable"
            );
            return sidecar_error(
                StatusCode::BAD_GATEWAY,
                &format!("upstream unreachable: {e}"),
            );
        }
    };

    let status = upstream.status();
    let headers = response_headers(upstream.headers());
    let is_sse = is_sse_response(upstream.headers());
    tracing::info!(
        request_id = %id, client = %client, method = %method, path = %path,
        status = status.as_u16(), ms = started.elapsed().as_millis() as u64, "proxy"
    );

    let body = if is_sse {
        sanitized_stream(upstream.bytes_stream(), id)
    } else {
        Body::from_stream(upstream.bytes_stream())
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// Handle a chat-completion body: budget rewrite, tool policy, then stream or non-stream rating.
async fn chat_completion(
    app: App,
    parts: Parts,
    mut value: Value,
    id: String,
    client: &'static str,
    method: Method,
    path: String,
) -> Response {
    let plan = Plan::from_request(&value);
    if let Some(n) = plan.apply(&mut value) {
        tracing::debug!(request_id = %id, max_tokens = n, "raised max_tokens to fit answer reserve");
    }
    let policy = ToolPolicy::from_request(&value);
    let stream = value
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = value
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    let body = serde_json::to_vec(&value).expect("request body is serializable");
    let mut headers = request_headers(&parts.headers);
    if let Ok(v) = HeaderValue::from_str(&id) {
        headers.insert("x-request-id", v);
    }
    let url = upstream_url(&app.upstream, &parts.uri);

    if stream {
        let mut obs = Observer::new(id.clone(), client, model.clone(), path.clone(), true);
        let builder = app
            .client
            .request(method.clone(), &url)
            .headers(headers.clone())
            .body(Bytes::from(body));
        let upstream = match builder.send().await {
            Ok(r) => r,
            Err(e) => {
                obs.finish();
                tracing::warn!(request_id = %id, error = %e, "upstream unreachable");
                return sidecar_error(
                    StatusCode::BAD_GATEWAY,
                    &format!("upstream unreachable: {e}"),
                );
            }
        };
        let status = upstream.status();
        obs.on_response(status.as_u16());
        let mut resp_headers = response_headers(upstream.headers());
        // The rating pipeline rewrites the stream, so the upstream's Content-Length no longer
        // holds; drop it so hyper frames this as a chunked stream.
        resp_headers.remove(header::CONTENT_LENGTH);

        if is_sse_response(upstream.headers()) {
            let body = rating_body(
                app.clone(),
                upstream.bytes_stream(),
                method,
                url,
                headers,
                value,
                plan,
                policy,
                id.clone(),
                obs,
            );
            let mut response = Response::new(body);
            *response.status_mut() = status;
            *response.headers_mut() = resp_headers;
            response
        } else {
            obs.finish();
            let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
            *response.status_mut() = status;
            *response.headers_mut() = resp_headers;
            response
        }
    } else {
        non_stream_completion(
            app, headers, url, method, value, policy, id, client, model, path,
        )
        .await
    }
}

/// Non-streaming chat completion: strip tags, validate tool calls, force the finish reason, and
/// fix the Content-Length on the re-serialized body.
#[allow(clippy::too_many_arguments)]
async fn non_stream_completion(
    app: App,
    headers: HeaderMap,
    url: String,
    method: Method,
    value: Value,
    policy: ToolPolicy,
    id: String,
    client: &'static str,
    model: String,
    path: String,
) -> Response {
    let request_body = serde_json::to_vec(&value).expect("request body is serializable");
    let mut obs = Observer::new(id.clone(), client, model, path.clone(), false);
    let upstream = match app
        .client
        .request(method, &url)
        .headers(headers)
        .body(Bytes::from(request_body))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            obs.finish();
            tracing::warn!(request_id = %id, error = %e, "upstream unreachable");
            return sidecar_error(
                StatusCode::BAD_GATEWAY,
                &format!("upstream unreachable: {e}"),
            );
        }
    };
    let status = upstream.status();
    obs.on_response(status.as_u16());
    let mut resp_headers = response_headers(upstream.headers());

    let upstream_body = match upstream.bytes().await {
        Ok(b) => b,
        Err(e) => {
            obs.finish();
            tracing::warn!(request_id = %id, error = %e, "upstream read failed");
            return sidecar_error(
                StatusCode::BAD_GATEWAY,
                &format!("upstream read failed: {e}"),
            );
        }
    };

    let mut stripped = 0u64;
    let mut out_body = upstream_body.clone();
    if let Ok(mut value) = serde_json::from_slice::<Value>(&upstream_body) {
        let mut calls = CallBuffer::new();
        let mut modified = false;
        if let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) {
            for choice in choices.iter_mut() {
                if let Some(message) = choice.get_mut("message").and_then(Value::as_object_mut) {
                    if let Some(Value::String(content)) = message.get_mut("content") {
                        let (cleaned, n) = strip_tags(content);
                        stripped += n;
                        if cleaned != *content {
                            *content = cleaned;
                            modified = true;
                        }
                    }
                    if let Some(Value::String(rc)) = message.get_mut("reasoning_content") {
                        let (cleaned, n) = strip_tags(rc);
                        stripped += n;
                        if cleaned != *rc {
                            *rc = cleaned;
                            modified = true;
                        }
                    }
                    if let Some(Value::Array(tcs)) = message.get("tool_calls") {
                        calls.absorb_calls(tcs);
                        modified = true;
                    }
                }
                if let Some(Value::String(text)) = choice.get_mut("text") {
                    let (cleaned, n) = strip_tags(text);
                    stripped += n;
                    if cleaned != *text {
                        *text = cleaned;
                        modified = true;
                    }
                }
            }
        }

        let had_calls = !calls.is_empty();
        let res = calls.resolve(&policy);
        let valid = if res.valid.is_empty() {
            None
        } else {
            Some(Value::Array(res.valid))
        };
        let invalid = if res.invalid_text.is_empty() {
            None
        } else {
            Some(res.invalid_text)
        };
        let all_rejected = had_calls && valid.is_none();

        if valid.is_some() || invalid.is_some() || all_rejected {
            if let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) {
                if let Some(choice) = choices
                    .iter_mut()
                    .find(|c| c.get("message").and_then(Value::as_object).is_some())
                {
                    if let Some(message) = choice.get_mut("message").and_then(Value::as_object_mut)
                    {
                        if let Some(v) = valid {
                            message.insert("tool_calls".to_string(), v);
                        } else if message.remove("tool_calls").is_some() {
                            // tool_calls removed; already marked modified above
                        }
                        if let Some(inv) = invalid {
                            match message.get_mut("content") {
                                Some(Value::String(s)) => s.push_str(&inv),
                                _ => {
                                    message.insert("content".to_string(), Value::from(inv));
                                }
                            }
                        }
                        if all_rejected {
                            choice["finish_reason"] = Value::from("stop");
                        }
                        modified = true;
                    }
                }
            }
        }

        if modified {
            out_body = Bytes::from(serde_json::to_vec(&value).expect("response is serializable"));
            resp_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(out_body.len()));
        }
    }

    obs.on_body(&out_body);
    obs.set_stripped(stripped);
    obs.finish();

    let mut response = Response::new(Body::from(out_body));
    *response.status_mut() = status;
    *response.headers_mut() = resp_headers;
    response
}

/// Spawn the streaming rating task and return its response body.
#[allow(clippy::too_many_arguments)]
fn rating_body(
    app: App,
    first: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
    method: Method,
    url: String,
    headers: HeaderMap,
    body: Value,
    plan: Plan,
    policy: ToolPolicy,
    id: String,
    obs: Observer,
) -> Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        rating_task(
            app, first, method, url, headers, body, plan, policy, id, obs, tx,
        )
        .await;
    });
    Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }))
}

/// The per-request streaming pipeline: sanitize, validate tool calls, enforce the thinking cap
/// (with one retry), and emit the synthetic tool-call / terminal chunks.
#[allow(clippy::too_many_arguments)]
async fn rating_task(
    app: App,
    first: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
    method: Method,
    url: String,
    headers: HeaderMap,
    mut body: Value,
    mut plan: Plan,
    policy: ToolPolicy,
    id: String,
    mut obs: Observer,
    tx: Channel,
) {
    let mut retries = 0u32;
    let mut stripped_total = 0u64;
    let mut stream: Upstream = Box::pin(first);
    let mut retry_effort: Option<&'static str> = None;

    for attempt in 0..2u32 {
        let mut sse = SseSanitizer::new();
        let mut calls = CallBuffer::new();
        let mut guard = ThinkingGuard::new(plan.effective_cap());
        let mut held: Vec<u8> = Vec::new();
        let released = AtomicBool::new(false);
        let abort = AtomicBool::new(false);
        let cap_tripped = AtomicBool::new(false);
        let overrun_logged = AtomicBool::new(false);
        let mut meta: Option<Meta> = None;
        let mut last_finish_reason: Option<String> = None;

        let mut aborted = false;
        let mut errored = false;
        let mut client_gone = false;

        'stream: loop {
            let item = stream.next().await;
            match item {
                Some(Ok(bytes)) => {
                    let out = {
                        let mut hook = |value: &mut Value| -> bool {
                            let mut changed = false;
                            obs.on_delta(value);
                            if let Some(choices) =
                                value.get_mut("choices").and_then(Value::as_array_mut)
                            {
                                for choice in choices.iter_mut() {
                                    if let Some(delta) =
                                        choice.get_mut("delta").and_then(Value::as_object_mut)
                                    {
                                        if calls.absorb_delta(delta) {
                                            changed = true;
                                        }
                                        if let Some(rc) =
                                            delta.get("reasoning_content").and_then(Value::as_str)
                                        {
                                            if guard.add(rc) {
                                                if !released.load(Ordering::Relaxed) {
                                                    abort.store(true, Ordering::Relaxed);
                                                    cap_tripped.store(true, Ordering::Relaxed);
                                                } else if !overrun_logged.load(Ordering::Relaxed) {
                                                    overrun_logged.store(true, Ordering::Relaxed);
                                                    tracing::warn!(
                                                        request_id = %id,
                                                        "thinking budget overrun after release; cannot retry"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    // Once calls are buffered, the terminal chunk is ours: the
                                    // upstream's reason would otherwise be followed by a second one
                                    // after validation, and the usage chunk must stay last.
                                    if let Some(fr) =
                                        choice.get("finish_reason").and_then(Value::as_str)
                                    {
                                        if fr == "tool_calls" || !calls.is_empty() {
                                            if let Some(obj) = choice.as_object_mut() {
                                                obj.remove("finish_reason");
                                                changed = true;
                                            }
                                        } else {
                                            last_finish_reason = Some(fr.to_string());
                                        }
                                    }
                                }
                            }
                            if meta.is_none() {
                                meta = extract_meta(value);
                            }
                            changed
                        };
                        sse.push_with(&bytes, &mut hook)
                    };
                    let out = Bytes::from(out);
                    stripped_total += sse.stripped();

                    if abort.load(Ordering::Relaxed) && !released.load(Ordering::Relaxed) {
                        tracing::debug!(
                            request_id = %id,
                            cap_tripped = cap_tripped.load(Ordering::Relaxed),
                            "thinking cap tripped before release"
                        );
                        aborted = true;
                        break 'stream;
                    }

                    for (s, e) in event_ranges(&out) {
                        let event = out.slice(s..e);
                        if is_done_event(&event) {
                            break 'stream;
                        }
                        if emit_event(&tx, event, &mut held, &released).await.is_err() {
                            client_gone = true;
                            break 'stream;
                        }
                    }
                }
                Some(Err(e)) => {
                    tracing::warn!(request_id = %id, error = %e, "upstream stream error");
                    let _ = emit_sse_error(&tx, &format!("upstream stream error: {e}")).await;
                    let _ = emit_done(&tx).await;
                    errored = true;
                    break 'stream;
                }
                None => {
                    // End of stream: flush the sanitizer's held-back text first.
                    let tail = Bytes::from(sse.finish());
                    for (s, e) in event_ranges(&tail) {
                        let event = tail.slice(s..e);
                        if is_done_event(&event) {
                            break;
                        }
                        if emit_event(&tx, event, &mut held, &released).await.is_err() {
                            client_gone = true;
                            break;
                        }
                    }
                    break 'stream;
                }
            }
        }

        // A clean end of stream (not aborted, not errored, client still connected): resolve the
        // buffered tool calls and emit the synthetic + terminal chunks, then [DONE].
        if !client_gone
            && !aborted
            && !errored
            && resolve_and_emit(&tx, calls, &policy, &meta, last_finish_reason.as_deref())
                .await
                .is_ok()
        {
            let _ = emit_done(&tx).await;
        }

        if client_gone {
            break;
        }

        if aborted {
            if attempt == 0 {
                retries = 1;
                // Build the retry body: lower the effort, rewrite any numeric `reasoning_budget`,
                // and append a short nudge.
                let lowered = plan.effort().lower();
                if let Some(e) = lowered {
                    body["reasoning_effort"] = Value::from(e.as_str());
                }
                let lowered = lowered.unwrap_or(plan.effort());
                retry_effort = Some(lowered.as_str());
                if body
                    .get("reasoning_budget")
                    .map(Value::is_number)
                    .unwrap_or(false)
                {
                    body["reasoning_budget"] = Value::from(lowered.cap());
                }
                if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
                    msgs.push(json!({"role": "system", "content": NUDGE}));
                }
                plan = Plan::from_request(&body);

                let new_body = serde_json::to_vec(&body).expect("request body is serializable");
                let resp = app
                    .client
                    .request(method.clone(), &url)
                    .headers(headers.clone())
                    .body(Bytes::from(new_body))
                    .send()
                    .await;
                match resp {
                    Ok(r) => {
                        stream = Box::pin(r.bytes_stream());
                    }
                    Err(e) => {
                        tracing::error!(request_id = %id, error = %e, "retry upstream unreachable");
                        let _ = emit_sse_error(&tx, &format!("upstream unreachable: {e}")).await;
                        let _ = emit_done(&tx).await;
                        break;
                    }
                }
            } else {
                // The retry also tripped the cap: give up with a readable message.
                let effort = retry_effort.unwrap_or(plan.effort().as_str());
                tracing::error!(request_id = %id, effort, "thinking budget exceeded");
                let _ = emit_give_up(&tx, &meta, effort).await;
                let _ = emit_done(&tx).await;
                break;
            }
        } else {
            // Ended normally (or after a stream error): no retry.
            break;
        }
    }

    obs.set_stripped(stripped_total);
    obs.set_retries(retries);
    obs.finish();
}

/// Resolve buffered tool calls and emit, in order: the `tool_calls` chunk, the `invalid_text`
/// chunk, and the terminal chunk. `[DONE]` is emitted separately by the caller.
async fn resolve_and_emit(
    tx: &Channel,
    calls: CallBuffer,
    policy: &ToolPolicy,
    meta: &Option<Meta>,
    last_finish_reason: Option<&str>,
) -> Result<(), ()> {
    let had_calls = !calls.is_empty();
    let res = calls.resolve(policy);

    // Only synthesise a terminal chunk when something was withheld (buffered tool calls) or the
    // upstream ended without a finish_reason. A clean stream that already terminated keeps its own
    // chunk, so the usage chunk stays last, as clients expect.
    if !had_calls && res.invalid_text.is_empty() && last_finish_reason.is_some() {
        return Ok(());
    }

    let finish: &str = if !res.valid.is_empty() {
        "tool_calls"
    } else if had_calls {
        "stop"
    } else {
        match last_finish_reason {
            Some(r) if r != "tool_calls" => r,
            _ => "stop",
        }
    };

    if !res.valid.is_empty() {
        let mut delta = Map::new();
        delta.insert("role".to_string(), Value::from("assistant"));
        delta.insert("tool_calls".to_string(), Value::Array(res.valid));
        let chunk = synthetic_chunk(meta, Value::Object(delta), None);
        send_data(tx, &chunk).await?;
    }
    if !res.invalid_text.is_empty() {
        let mut delta = Map::new();
        delta.insert("role".to_string(), Value::from("assistant"));
        delta.insert("content".to_string(), Value::from(res.invalid_text));
        let chunk = synthetic_chunk(meta, Value::Object(delta), None);
        send_data(tx, &chunk).await?;
    }

    let terminal = synthetic_chunk(meta, Value::Object(Map::new()), Some(finish));
    send_data(tx, &terminal).await
}

/// Build a `chat.completion.chunk` object reusing `meta`, with the given `delta` and `finish_reason`.
fn synthetic_chunk(meta: &Option<Meta>, delta: Value, finish: Option<&str>) -> Value {
    let mut obj = Map::new();
    let object = meta
        .as_ref()
        .and_then(|m| m.object.clone())
        .unwrap_or_else(|| "chat.completion.chunk".to_string());
    obj.insert("object".to_string(), Value::from(object));
    if let Some(m) = meta.as_ref() {
        if let Some(id) = &m.id {
            obj.insert("id".to_string(), Value::from(id.clone()));
        }
        if let Some(created) = m.created {
            obj.insert("created".to_string(), Value::from(created));
        }
        if let Some(model) = &m.model {
            obj.insert("model".to_string(), Value::from(model.clone()));
        }
    }
    obj.insert(
        "choices".to_string(),
        json!([{ "index": 0, "delta": delta, "finish_reason": finish }]),
    );
    Value::Object(obj)
}

fn extract_meta(value: &Value) -> Option<Meta> {
    let id = value.get("id").and_then(Value::as_str).map(String::from);
    let model = value.get("model").and_then(Value::as_str).map(String::from);
    let object = value
        .get("object")
        .and_then(Value::as_str)
        .map(String::from);
    let created = value.get("created").and_then(Value::as_i64);
    if id.is_none() && model.is_none() && object.is_none() {
        None
    } else {
        Some(Meta {
            id,
            model,
            object,
            created,
        })
    }
}

/// Split sanitizer output into canonical SSE events: each complete event ends with `\n\n`.
fn event_ranges(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\n' && bytes[i + 1] == b'\n' {
            ranges.push((start, i + 2));
            start = i + 2;
            i = start;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        ranges.push((start, bytes.len()));
    }
    ranges
}

fn is_done_event(event: &[u8]) -> bool {
    for line in event.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(payload) = line.strip_prefix(b"data:") {
            if trim_ascii(payload) == b"[DONE]" {
                return true;
            }
        }
    }
    false
}

/// True when the event should be held back: a JSON object whose choices carry no content, no tool
/// calls, and no non-null finish reason (reasoning deltas, role deltas, empty deltas).
fn classify_holdable(event: &[u8]) -> bool {
    let mut data = None;
    let mut count = 0;
    for line in event.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(payload) = line.strip_prefix(b"data:") {
            count += 1;
            if count > 1 {
                return false;
            }
            data = Some(payload);
        }
    }
    let Some(payload) = data else { return false };
    let Ok(value) = serde_json::from_slice::<Value>(trim_ascii(payload)) else {
        return false;
    };
    !is_release(&value)
}

fn is_release(value: &Value) -> bool {
    let Some(choices) = value.get("choices").and_then(Value::as_array) else {
        return true;
    };
    if choices.is_empty() {
        return true;
    }
    for choice in choices {
        if choice
            .get("finish_reason")
            .map(|f| !f.is_null())
            .unwrap_or(false)
        {
            return true;
        }
        // Legacy `/v1/completions` streaming carries `text` on the choice, not in `delta`.
        if let Some(t) = choice.get("text") {
            if t.as_str().map(|s| !s.is_empty()).unwrap_or(false) {
                return true;
            }
        }
        if let Some(delta) = choice.get("delta").and_then(Value::as_object) {
            if let Some(c) = delta.get("content") {
                if c.as_str().map(|s| !s.is_empty()).unwrap_or(false) {
                    return true;
                }
            }
            if delta
                .get("tool_calls")
                .map(|t| !t.is_null())
                .unwrap_or(false)
            {
                return true;
            }
        }
    }
    false
}

async fn emit_event(
    tx: &Channel,
    event: Bytes,
    held: &mut Vec<u8>,
    released: &AtomicBool,
) -> Result<(), ()> {
    if classify_holdable(&event) && !released.load(Ordering::Relaxed) {
        held.extend_from_slice(&event);
        return Ok(());
    }
    if !released.load(Ordering::Relaxed) {
        released.store(true, Ordering::Relaxed);
        if !held.is_empty() {
            let h = std::mem::take(held);
            if tx.send(Ok(Bytes::from(h))).await.is_err() {
                return Err(());
            }
        }
    }
    if !event.is_empty() && tx.send(Ok(event)).await.is_err() {
        return Err(());
    }
    Ok(())
}

async fn send_data(tx: &Channel, value: &Value) -> Result<(), ()> {
    let line = format!("data: {value}\n\n");
    if tx.send(Ok(Bytes::from(line))).await.is_err() {
        return Err(());
    }
    Ok(())
}

async fn emit_sse_error(tx: &Channel, message: &str) -> Result<(), ()> {
    let body = json!({ "error": { "message": message, "type": "sidecar_error" } });
    send_data(tx, &body).await
}

async fn emit_done(tx: &Channel) -> Result<(), ()> {
    if tx
        .send(Ok(Bytes::from_static(b"data: [DONE]\n\n")))
        .await
        .is_err()
    {
        return Err(());
    }
    Ok(())
}

async fn emit_give_up(tx: &Channel, meta: &Option<Meta>, effort: &str) -> Result<(), ()> {
    let content = format!(
        "[sidecar] thinking budget exceeded at {effort}; increase max_tokens or lower reasoning effort."
    );
    let mut delta = Map::new();
    delta.insert("content".to_string(), Value::from(content));
    let chunk = synthetic_chunk(meta, Value::Object(delta), Some("stop"));
    send_data(tx, &chunk).await
}

/// Wrap an upstream SSE byte stream with the control-token sanitizer (pass-through path).
fn sanitized_stream(
    upstream: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
    id: String,
) -> Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        let mut upstream = std::pin::pin!(upstream);
        let mut sse = SseSanitizer::new();
        while let Some(chunk) = upstream.next().await {
            match chunk {
                Ok(bytes) => {
                    let out = sse.push(&bytes);
                    if !out.is_empty() && tx.send(Ok(Bytes::from(out))).await.is_err() {
                        return; // client went away
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    return;
                }
            }
        }
        let tail = sse.finish();
        if !tail.is_empty() {
            let _ = tx.send(Ok(Bytes::from(tail))).await;
        }
        if sse.stripped() > 0 {
            tracing::warn!(request_id = %id, stripped = sse.stripped(), "control tokens stripped");
        }
    });
    Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }))
}

fn is_sse_response(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.trim()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        })
        .unwrap_or(false)
}

fn request_id(incoming: &HeaderMap) -> String {
    if let Some(v) = incoming.get("x-request-id").and_then(|v| v.to_str().ok()) {
        if !v.is_empty() && v.len() <= 128 {
            return v.to_string();
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("ie-{nanos:x}-{:x}", REQ_SEQ.fetch_add(1, Ordering::Relaxed))
}

fn client_kind(ua: Option<&HeaderValue>) -> &'static str {
    let ua = ua.and_then(|v| v.to_str().ok()).unwrap_or("");
    if ua.contains("Python-urllib") || ua.contains("anthropic") {
        "claude"
    } else if ua.to_ascii_lowercase().contains("opencode") || ua.contains("Bun/") {
        "opencode"
    } else if ua.starts_with("curl/") {
        "curl"
    } else {
        "other"
    }
}

fn sidecar_error(status: StatusCode, message: &str) -> Response {
    let body = json!({
        "error": { "message": message, "type": "sidecar_error" }
    });
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn trim_ascii(mut b: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = b {
        if first.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = b {
        if last.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    b
}
