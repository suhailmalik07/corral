//! End-to-end tests: a mock upstream and the real router (`ie_sidecar::app::app`), driven over
//! loopback with `reqwest`. Ports are always `127.0.0.1:0`.

use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
    routing::post,
    Router,
};
use bytes::Bytes;
use ie_sidecar::app::app;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

const NUDGE: &str =
    "Stop analysing and answer now. At most a short reasoning pass, then produce the final answer.";

#[derive(Clone)]
struct Mock {
    responses: Arc<Mutex<VecDeque<MockResponse>>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

enum MockResponse {
    Sse(Bytes),
    Json(Bytes),
}

async fn mock_handler(State(mock): State<Mock>, req: Request) -> Response {
    let body = axum::body::to_bytes(req.into_body(), 64 * 1024 * 1024)
        .await
        .unwrap();
    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        mock.requests.lock().unwrap().push(v);
    }
    let resp = mock
        .responses
        .lock()
        .unwrap()
        .pop_front()
        .expect("no scripted response");
    match resp {
        MockResponse::Sse(b) => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from(b))
            .unwrap(),
        MockResponse::Json(b) => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(b))
            .unwrap(),
    }
}

async fn spawn_mock() -> (SocketAddr, Mock) {
    let mock = Mock {
        responses: Arc::new(Mutex::new(VecDeque::new())),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let router = Router::new()
        .route("/v1/chat/completions", post(mock_handler))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (addr, mock)
}

async fn spawn_sidecar(upstream: SocketAddr) -> SocketAddr {
    let router = app(format!("http://{upstream}"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    addr
}

async fn body_text(resp: reqwest::Response) -> String {
    String::from_utf8(resp.bytes().await.unwrap().to_vec()).unwrap()
}

/// POST a JSON body without the (disabled) reqwest `json` feature.
async fn post_json(client: &reqwest::Client, url: &str, v: &Value) -> reqwest::Response {
    client
        .post(url)
        .header("content-type", "application/json")
        .body(serde_json::to_string(v).unwrap())
        .send()
        .await
        .unwrap()
}

/// One SSE event block from a JSON value.
fn event(v: Value) -> String {
    format!("data: {v}\n\n")
}

fn finish_reasons(sse: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in sse.lines() {
        let Some(p) = line.strip_prefix("data:") else {
            continue;
        };
        let p = p.trim();
        if p == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(p) else {
            continue;
        };
        for choice in v["choices"].as_array().into_iter().flatten() {
            if let Some(f) = choice.get("finish_reason").and_then(Value::as_str) {
                out.push(f.to_string());
            }
        }
    }
    out
}

fn tool_call_arguments(sse: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in sse.lines() {
        let Some(p) = line.strip_prefix("data:") else {
            continue;
        };
        let p = p.trim();
        if p == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(p) else {
            continue;
        };
        for choice in v["choices"].as_array().into_iter().flatten() {
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            for tc in delta
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(args) = tc["function"]["arguments"].as_str() {
                    out.push(args.to_string());
                }
            }
        }
    }
    out
}

#[tokio::test]
async fn end_to_end() {
    let (mock_addr, mock) = spawn_mock().await;
    let sidecar_addr = spawn_sidecar(mock_addr).await;
    let client = reqwest::Client::new();
    let base = format!("http://{sidecar_addr}");

    // (a) leak fixture: tags stripped, [DONE] and usage survive.
    {
        let leak = Bytes::from(include_str!("fixtures/leak.sse").to_string());
        mock.responses
            .lock()
            .unwrap()
            .push_back(MockResponse::Sse(leak));
        let resp = post_json(
            &client,
            &format!("{base}/v1/chat/completions"),
            &json!({
                "model": "inkling2-mini",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        let out = body_text(resp).await;
        assert!(!out.contains("<|"), "leaked tag in: {out}");
        assert!(out.contains("data: [DONE]"), "[DONE] lost");
        assert!(out.contains("prompt_tokens"), "usage chunk lost");
        // A clean stream must not gain a second finish chunk (it would follow the usage chunk).
        let reasons = finish_reasons(&out);
        assert_eq!(
            reasons,
            vec!["stop".to_string()],
            "clean stream finish chunks: {reasons:?}"
        );
    }

    // (b) unknown function tool call: no `tool_calls`, rejection text, terminal `stop`.
    {
        let mut sse = String::new();
        sse.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": null}]
        })));
        sse.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {"content": "Sure, calling a tool."}, "finish_reason": null}]
        })));
        sse.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                "function": {"name": "get_forecast", "arguments": "{\"city\":\"Paris\"}"}}]}, "finish_reason": null}]
        })));
        sse.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        })));
        sse.push_str("data: [DONE]\n\n");
        mock.responses
            .lock()
            .unwrap()
            .push_back(MockResponse::Sse(Bytes::from(sse)));

        let resp = post_json(
            &client,
            &format!("{base}/v1/chat/completions"),
            &json!({
                "model": "inkling2-mini",
                "stream": true,
                "tools": [{"type": "function", "function": {"name": "get_weather"}}],
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        let out = body_text(resp).await;
        assert!(!out.contains("\"tool_calls\""), "tool_calls leaked: {out}");
        assert!(out.contains("unknown function"), "missing rejection text");
        let reasons = finish_reasons(&out);
        assert_eq!(
            reasons.last().map(String::as_str),
            Some("stop"),
            "finish: {reasons:?}"
        );
    }

    // (c) valid tool call: byte-identical arguments, `tool_calls` finish, only after the stream.
    {
        let mut sse = String::new();
        sse.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": null}]
        })));
        sse.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {"content": "Let me check."}, "finish_reason": null}]
        })));
        sse.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}]}, "finish_reason": null}]
        })));
        sse.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        })));
        sse.push_str("data: [DONE]\n\n");
        mock.responses
            .lock()
            .unwrap()
            .push_back(MockResponse::Sse(Bytes::from(sse)));

        let resp = post_json(
            &client,
            &format!("{base}/v1/chat/completions"),
            &json!({
                "model": "inkling2-mini",
                "stream": true,
                "tools": [{"type": "function", "function": {"name": "get_weather"}}],
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        let out = body_text(resp).await;
        assert_eq!(
            tool_call_arguments(&out),
            vec![r#"{"city":"Paris"}"#],
            "arguments not byte-identical"
        );
        let reasons = finish_reasons(&out);
        assert_eq!(
            reasons.last().map(String::as_str),
            Some("tool_calls"),
            "finish: {reasons:?}"
        );
        let content_idx = out.find("Let me check.").expect("content present");
        let tool_idx = out.find("\"tool_calls\"").expect("tool_calls present");
        assert!(
            tool_idx > content_idx,
            "tool call arrived before the buffered stream ended"
        );
    }

    // (d) cap tripped before content: exactly two upstream requests; retry lowers effort + nudge;
    // the client sees only the retried attempt's text.
    {
        mock.requests.lock().unwrap().clear();
        // First attempt: reasoning-only that exceeds the cap.
        let mut first = String::new();
        for _ in 0..100 {
            first.push_str(&event(json!({
                "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
                "choices": [{"index": 0, "delta": {"reasoning_content": "X".repeat(20)}, "finish_reason": null}]
            })));
        }
        // Second attempt: short reasoning + content.
        let mut second = String::new();
        second.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {"reasoning_content": "brief"}, "finish_reason": null}]
        })));
        second.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {"content": "Hello from retry"}, "finish_reason": null}]
        })));
        second.push_str(&event(json!({
            "id": "m", "object": "chat.completion.chunk", "model": "inkling2-mini",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        })));
        second.push_str("data: [DONE]\n\n");
        {
            let mut q = mock.responses.lock().unwrap();
            q.push_back(MockResponse::Sse(Bytes::from(first)));
            q.push_back(MockResponse::Sse(Bytes::from(second)));
        }

        let resp = post_json(
            &client,
            &format!("{base}/v1/chat/completions"),
            &json!({
                "model": "inkling2-mini",
                "stream": true,
                "reasoning_effort": "high",
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        let out = body_text(resp).await;

        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "expected exactly two upstream requests");
        assert_eq!(
            requests[1]["reasoning_effort"], "medium",
            "retry effort not lowered"
        );
        let msgs = requests[1]["messages"]
            .as_array()
            .expect("messages is an array");
        assert_eq!(msgs.last().unwrap()["role"], "system");
        assert_eq!(msgs.last().unwrap()["content"], NUDGE);
        drop(requests);

        assert!(
            out.contains("Hello from retry"),
            "retry text missing: {out}"
        );
        assert!(
            !out.contains("XXXXX"),
            "first attempt's reasoning leaked: {out}"
        );
    }

    // (e) non-stream chat completion with a leaked tag: cleaned in-place, valid JSON.
    {
        let body = Bytes::from(
            r#"{"id":"m","object":"chat.completion","model":"inkling2-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hello <|content_thinking|>world"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#,
        );
        mock.responses
            .lock()
            .unwrap()
            .push_back(MockResponse::Json(body));

        let resp = post_json(
            &client,
            &format!("{base}/v1/chat/completions"),
            &json!({
                "model": "inkling2-mini",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        let out = body_text(resp).await;
        let v: Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(v["choices"][0]["message"]["content"], "Hello world");
        assert!(!out.contains("<|"), "tag not stripped: {out}");
    }

    // (f) metrics increment and /requests returns the newest request.
    {
        let resp = client.get(format!("{base}/metrics")).send().await.unwrap();
        assert!(resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/plain"));
        let metrics = body_text(resp).await;
        assert!(
            metrics.contains("ie_sidecar_requests_total{"),
            "no request counted: {metrics}"
        );

        let resp = client
            .get(format!("{base}/requests?limit=1"))
            .send()
            .await
            .unwrap();
        let reqs: Value = serde_json::from_str(&body_text(resp).await).unwrap();
        let arr = reqs.as_array().expect("requests is an array");
        assert_eq!(arr.len(), 1, "limit=1 returns one entry");
        assert!(arr[0].get("id").is_some(), "newest request has an id");
        assert!(arr[0].get("path").is_some());

        // Non-numeric limit => 400 sidecar error.
        let resp = client
            .get(format!("{base}/requests?limit=abc"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
