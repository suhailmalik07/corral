//! Per-request observability (HANDOVER-SIDECAR.md §3A item 6).
//!
//! One structured log line per request — id, client, model, prompt/completion/reasoning tokens,
//! retries, stripped-tag count, TTFT, decode tok/s — plus cheap process-wide counters and a
//! Prometheus text renderer for an optional `/metrics` route.
//!
//! Required public API (keep names; `main.rs` will be wired to them):
//!
//! - `Observer::new(id, client, model, path, stream)`
//! - `on_response(&mut self, status: u16)`
//! - `on_delta(&mut self, &Value)` — one SSE `data:` chunk; learns `usage`, marks the first output
//!   token (for TTFT) and the latest one (for decode rate), and counts text for the estimate fallback
//! - `on_body(&mut self, &[u8])` — non-stream body: parse if possible, otherwise ignore
//! - `set_retries(&mut self, u32)`, `set_stripped(&mut self, u64)`
//! - `finish(self)` — emits the log line and bumps the global counters
//! - `render_metrics() -> String` — Prometheus exposition format
//! - `recent_requests_json(limit: usize) -> String` — JSON array of the last N finished requests,
//!   newest first, for `GET /requests?limit=N` and the GPUI dashboard
//!
//! Token counts come from `usage` when the engine sends it, and fall back to an estimate otherwise;
//! the log line and the recent-requests record say which (`tokens_src`).
//!
//! Metric names are a contract with the dashboard (`../dashboard/`); do not rename them:
//!
//! ```text
//! ie_sidecar_requests_total{client="opencode|claude|curl|other",status="2xx|4xx|5xx|err"} N
//! ie_sidecar_prompt_tokens_total N
//! ie_sidecar_completion_tokens_total N
//! ie_sidecar_reasoning_tokens_total N
//! ie_sidecar_stripped_tags_total N
//! ie_sidecar_retries_total N
//! ie_sidecar_ttft_ms_sum N / ie_sidecar_ttft_ms_count N
//! ie_sidecar_decode_tps_sum N / ie_sidecar_decode_tps_count N
//! ie_sidecar_request_ms_sum N / ie_sidecar_request_ms_count N
//! ```

use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Capacity of the recent-requests ring buffer.
const RING_CAP: usize = 200;

/// The four client labels, in fixed index order (index 3 is the fallback).
const CLIENTS: [&str; 4] = ["opencode", "claude", "curl", "other"];
/// The four status-class labels, in fixed index order (index 3 is the fallback).
const STATUSES: [&str; 4] = ["2xx", "4xx", "5xx", "err"];

// ---------------------------------------------------------------------------------------------
// Process-wide counters. All atomics, so the hot path (finish) never takes a lock. The ring
// buffer is the one Mutex, and it is only for the dashboard poller, not the request path.
// ---------------------------------------------------------------------------------------------

/// Requests by client × status class, laid out as a fixed `[client][status]` matrix.
#[rustfmt::skip]
static REQUEST_TOTAL: [[AtomicU64; 4]; 4] = [
    [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
    [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
    [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
    [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
];
static PROMPT_TOKENS: AtomicU64 = AtomicU64::new(0);
static COMPLETION_TOKENS: AtomicU64 = AtomicU64::new(0);
static REASONING_TOKENS: AtomicU64 = AtomicU64::new(0);
static STRIPPED_TAGS: AtomicU64 = AtomicU64::new(0);
static RETRIES: AtomicU64 = AtomicU64::new(0);

static TTFT_SUM: AtomicU64 = AtomicU64::new(0);
static TTFT_COUNT: AtomicU64 = AtomicU64::new(0);
static DECODE_SUM: AtomicF64 = AtomicF64::new();
static DECODE_COUNT: AtomicU64 = AtomicU64::new(0);
static MS_SUM: AtomicU64 = AtomicU64::new(0);
static MS_COUNT: AtomicU64 = AtomicU64::new(0);

/// Most recently finished requests, newest first.
static RING: Mutex<VecDeque<Value>> = Mutex::new(VecDeque::new());

/// Lock-free `f64` accumulator built on `AtomicU64` (compare-and-swap on the bit pattern), so the
/// decode-tok/s sum needs no lock on the request path.
struct AtomicF64(AtomicU64);

impl AtomicF64 {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    fn load(&self, order: Ordering) -> f64 {
        f64::from_bits(self.0.load(order))
    }

    #[cfg(test)]
    fn store(&self, v: f64, order: Ordering) {
        self.0.store(v.to_bits(), order);
    }

    fn add(&self, v: f64) {
        let mut cur = self.0.load(Ordering::Relaxed);
        loop {
            let next = f64::from_bits(cur) + v;
            match self.0.compare_exchange_weak(
                cur,
                next.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Clock abstraction: wall-clock in production, an externally driven counter in tests.
// ---------------------------------------------------------------------------------------------

/// Monotonic + wall-clock time source. A trait so tests can inject deterministic timestamps.
trait Clock: Send {
    /// Monotonic milliseconds. Deliberately arbitrary origin: all timings are deltas from the
    /// value captured at `Observer` construction.
    fn now_ms(&self) -> u64;
    /// Unix epoch milliseconds, for the `at_ms` field.
    fn epoch_ms(&self) -> u64;
}

/// Real clock. `now_ms` is elapsed since this instance was created, so each observer starts at 0.
struct WallClock(Instant);

impl Clock for WallClock {
    fn now_ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
    fn epoch_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// Token counts learned from `usage`, if any.
#[derive(Default)]
struct Usage {
    prompt: Option<u64>,
    completion: Option<u64>,
    reasoning: Option<u64>,
}

/// The resolved token figures handed to the log line, counters and recent-requests record.
struct Resolved {
    prompt: u64,
    completion: u64,
    reasoning: u64,
    /// `"usage"` when any `usage` object arrived, `"estimated"` otherwise.
    src: &'static str,
}

/// One in-flight request being observed.
pub struct Observer {
    id: String,
    client: &'static str,
    model: String,
    path: String,
    stream: bool,
    status: u16,
    retries: u32,
    stripped: u64,

    clock: Box<dyn Clock>,
    start_ms: u64,
    first_token_ms: Option<u64>,
    last_token_ms: Option<u64>,

    usage: Usage,
    got_usage: bool,
    /// Characters seen across `content` (and legacy `text`) fields.
    content_chars: usize,
    /// Characters seen across `reasoning_content` fields.
    reasoning_chars: usize,
}

impl Observer {
    pub fn new(
        id: String,
        client: &'static str,
        model: String,
        path: String,
        stream: bool,
    ) -> Self {
        Self::with_clock(
            id,
            client,
            model,
            path,
            stream,
            Box::new(WallClock(Instant::now())),
        )
    }

    fn with_clock(
        id: String,
        client: &'static str,
        model: String,
        path: String,
        stream: bool,
        clock: Box<dyn Clock>,
    ) -> Self {
        let start_ms = clock.now_ms();
        Observer {
            id,
            client,
            model,
            path,
            stream,
            status: 0,
            retries: 0,
            stripped: 0,
            clock,
            start_ms,
            first_token_ms: None,
            last_token_ms: None,
            usage: Usage::default(),
            got_usage: false,
            content_chars: 0,
            reasoning_chars: 0,
        }
    }

    /// Record the HTTP status once the upstream response headers arrive.
    pub fn on_response(&mut self, status: u16) {
        self.status = status;
    }

    /// Feed one SSE `data:` JSON object (a streaming chunk).
    pub fn on_delta(&mut self, chunk: &Value) {
        self.learn_usage(chunk);

        let mut content = 0usize;
        let mut reasoning = 0usize;
        let mut has_output = false;

        if let Some(choices) = chunk.get("choices").and_then(Value::as_array) {
            for choice in choices {
                let Some(delta) = choice.get("delta") else {
                    continue;
                };
                if let Some(s) = delta.get("content").and_then(Value::as_str) {
                    let n = s.chars().count();
                    content += n;
                    if n > 0 {
                        has_output = true;
                    }
                }
                if let Some(s) = delta.get("reasoning_content").and_then(Value::as_str) {
                    let n = s.chars().count();
                    reasoning += n;
                    if n > 0 {
                        has_output = true;
                    }
                }
                if delta
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|tc| !tc.is_empty())
                    .unwrap_or(false)
                {
                    has_output = true;
                }
            }
        }

        self.content_chars += content;
        self.reasoning_chars += reasoning;

        if has_output {
            let now = self.clock.now_ms();
            if self.first_token_ms.is_none() {
                self.first_token_ms = Some(now);
            }
            self.last_token_ms = Some(now);
        }
    }

    /// Feed a buffered non-stream response body. Ignored if it is not valid JSON.
    pub fn on_body(&mut self, body: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return;
        };
        self.learn_usage(&value);

        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            return;
        };
        let Some(choice) = choices.first() else {
            return;
        };

        if let Some(msg) = choice.get("message") {
            if let Some(s) = msg.get("content").and_then(Value::as_str) {
                self.content_chars += s.chars().count();
            }
            if let Some(s) = msg.get("reasoning_content").and_then(Value::as_str) {
                self.reasoning_chars += s.chars().count();
            }
        }
        // Legacy completions endpoint.
        if let Some(s) = choice.get("text").and_then(Value::as_str) {
            self.content_chars += s.chars().count();
        }
    }

    pub fn set_retries(&mut self, n: u32) {
        self.retries = n;
    }

    pub fn set_stripped(&mut self, n: u64) {
        self.stripped = n;
    }

    /// Emit the log line, bump the global counters, and push the request into the ring buffer.
    pub fn finish(self) {
        let resolved = self.resolve_tokens();
        let (ms, ttft_ms, decode_tps) = self.timings();

        tracing::info!(
            target: "ie_sidecar::request",
            request_id = %self.id,
            client = %self.client,
            model = %self.model,
            path = %self.path,
            stream = self.stream,
            status = self.status,
            ms = ms,
            ttft_ms = ttft_ms,
            decode_tps = decode_tps,
            prompt_tokens = resolved.prompt,
            completion_tokens = resolved.completion,
            reasoning_tokens = resolved.reasoning,
            tokens_src = %resolved.src,
            retries = self.retries,
            stripped = self.stripped,
            "request"
        );

        let ci = client_index(self.client);
        let si = status_class(self.status);
        REQUEST_TOTAL[ci][si].fetch_add(1, Ordering::Relaxed);
        PROMPT_TOKENS.fetch_add(resolved.prompt, Ordering::Relaxed);
        COMPLETION_TOKENS.fetch_add(resolved.completion, Ordering::Relaxed);
        REASONING_TOKENS.fetch_add(resolved.reasoning, Ordering::Relaxed);
        STRIPPED_TAGS.fetch_add(self.stripped, Ordering::Relaxed);
        RETRIES.fetch_add(self.retries as u64, Ordering::Relaxed);
        TTFT_SUM.fetch_add(ttft_ms, Ordering::Relaxed);
        TTFT_COUNT.fetch_add(1, Ordering::Relaxed);
        DECODE_SUM.add(decode_tps);
        DECODE_COUNT.fetch_add(1, Ordering::Relaxed);
        MS_SUM.fetch_add(ms, Ordering::Relaxed);
        MS_COUNT.fetch_add(1, Ordering::Relaxed);

        let at_ms = self.clock.epoch_ms();
        let entry = serde_json::json!({
            "id": self.id,
            "client": self.client,
            "model": self.model,
            "path": self.path,
            "stream": self.stream,
            "status": self.status,
            "ms": ms,
            "ttft_ms": ttft_ms,
            "decode_tps": decode_tps,
            "prompt_tokens": resolved.prompt,
            "completion_tokens": resolved.completion,
            "reasoning_tokens": resolved.reasoning,
            "tokens_src": resolved.src,
            "retries": self.retries,
            "stripped": self.stripped,
            "at_ms": at_ms,
        });

        let mut ring = RING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if ring.len() >= RING_CAP {
            ring.pop_back();
        }
        ring.push_front(entry);
    }

    /// Learn `usage` from a chunk/body, keeping the last non-null value per field.
    fn learn_usage(&mut self, value: &Value) {
        let Some(u) = value.get("usage") else { return };
        if u.is_null() {
            return;
        }
        self.got_usage = true;
        if let Some(p) = num_u64(&u["prompt_tokens"]) {
            self.usage.prompt = Some(p);
        }
        if let Some(c) = num_u64(&u["completion_tokens"]) {
            self.usage.completion = Some(c);
        }
        if let Some(r) = reasoning_tokens(u) {
            self.usage.reasoning = Some(r);
        }
    }

    /// Resolve final token counts: `usage` values when present, an estimate otherwise.
    fn resolve_tokens(&self) -> Resolved {
        let est_completion = ceil_div(self.content_chars + self.reasoning_chars, 4);
        let est_reasoning = ceil_div(self.reasoning_chars, 4);

        Resolved {
            prompt: self.usage.prompt.unwrap_or(0),
            completion: self.usage.completion.unwrap_or(est_completion),
            reasoning: self.usage.reasoning.unwrap_or(est_reasoning),
            src: if self.got_usage { "usage" } else { "estimated" },
        }
    }

    /// `(ms, ttft_ms, decode_tps)` using the injected clock. Decode rate is
    /// `(completion_tokens - 1) / seconds_between_first_and_last_token`, zero when there are
    /// fewer than two tokens or no interval.
    fn timings(&self) -> (u64, u64, f64) {
        let now = self.clock.now_ms();
        let ms = now.saturating_sub(self.start_ms);
        let ttft_ms = self
            .first_token_ms
            .map(|t| t.saturating_sub(self.start_ms))
            .unwrap_or(0);

        let completion = self.resolve_tokens().completion;
        let decode_tps = match (self.first_token_ms, self.last_token_ms) {
            (Some(first), Some(last)) if last > first && completion >= 2 => {
                let secs = (last - first) as f64 / 1000.0;
                (completion - 1) as f64 / secs
            }
            _ => 0.0,
        };

        (ms, ttft_ms, decode_tps)
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering.
// ---------------------------------------------------------------------------------------------

/// Prometheus exposition text for the whole process.
pub fn render_metrics() -> String {
    let mut out = String::with_capacity(1024);

    out.push_str("# TYPE ie_sidecar_requests_total counter\n");
    for (ci, client) in CLIENTS.iter().enumerate() {
        for (si, status) in STATUSES.iter().enumerate() {
            let n = REQUEST_TOTAL[ci][si].load(Ordering::Relaxed);
            if n > 0 {
                out.push_str(&format!(
                    "ie_sidecar_requests_total{{client=\"{client}\",status=\"{status}\"}} {n}\n"
                ));
            }
        }
    }

    out.push_str("# TYPE ie_sidecar_prompt_tokens_total counter\n");
    out.push_str(&format!(
        "ie_sidecar_prompt_tokens_total {}\n",
        PROMPT_TOKENS.load(Ordering::Relaxed)
    ));
    out.push_str("# TYPE ie_sidecar_completion_tokens_total counter\n");
    out.push_str(&format!(
        "ie_sidecar_completion_tokens_total {}\n",
        COMPLETION_TOKENS.load(Ordering::Relaxed)
    ));
    out.push_str("# TYPE ie_sidecar_reasoning_tokens_total counter\n");
    out.push_str(&format!(
        "ie_sidecar_reasoning_tokens_total {}\n",
        REASONING_TOKENS.load(Ordering::Relaxed)
    ));
    out.push_str("# TYPE ie_sidecar_stripped_tags_total counter\n");
    out.push_str(&format!(
        "ie_sidecar_stripped_tags_total {}\n",
        STRIPPED_TAGS.load(Ordering::Relaxed)
    ));
    out.push_str("# TYPE ie_sidecar_retries_total counter\n");
    out.push_str(&format!(
        "ie_sidecar_retries_total {}\n",
        RETRIES.load(Ordering::Relaxed)
    ));

    out.push_str("# TYPE ie_sidecar_ttft_ms_sum gauge\n");
    out.push_str(&format!(
        "ie_sidecar_ttft_ms_sum {}\n",
        TTFT_SUM.load(Ordering::Relaxed)
    ));
    out.push_str("# TYPE ie_sidecar_ttft_ms_count counter\n");
    out.push_str(&format!(
        "ie_sidecar_ttft_ms_count {}\n",
        TTFT_COUNT.load(Ordering::Relaxed)
    ));
    out.push_str("# TYPE ie_sidecar_decode_tps_sum gauge\n");
    out.push_str(&format!(
        "ie_sidecar_decode_tps_sum {}\n",
        DECODE_SUM.load(Ordering::Relaxed)
    ));
    out.push_str("# TYPE ie_sidecar_decode_tps_count counter\n");
    out.push_str(&format!(
        "ie_sidecar_decode_tps_count {}\n",
        DECODE_COUNT.load(Ordering::Relaxed)
    ));
    out.push_str("# TYPE ie_sidecar_request_ms_sum gauge\n");
    out.push_str(&format!(
        "ie_sidecar_request_ms_sum {}\n",
        MS_SUM.load(Ordering::Relaxed)
    ));
    out.push_str("# TYPE ie_sidecar_request_ms_count counter\n");
    out.push_str(&format!(
        "ie_sidecar_request_ms_count {}\n",
        MS_COUNT.load(Ordering::Relaxed)
    ));

    out
}

/// The last N finished requests as a JSON array, newest first. `limit` is clamped to `1..=200`.
pub fn recent_requests_json(limit: usize) -> String {
    let limit = limit.clamp(1, RING_CAP);
    let ring = RING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let items: Vec<Value> = ring.iter().take(limit).cloned().collect();
    drop(ring);
    serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string())
}

// ---------------------------------------------------------------------------------------------
// Helpers.
// ---------------------------------------------------------------------------------------------

/// `ceil(n / d)` as `u64`, overflow-free.
fn ceil_div(n: usize, d: usize) -> u64 {
    let q = n / d;
    let r = n % d;
    (q + usize::from(r != 0)) as u64
}

/// Non-negative integer from a JSON number (accepts `13`, `13.0`, rejects negative/NaN/fractional).
fn num_u64(v: &Value) -> Option<u64> {
    let Value::Number(n) = v else { return None };
    if let Some(u) = n.as_u64() {
        return Some(u);
    }
    n.as_f64().and_then(|f| {
        if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= u64::MAX as f64 {
            Some(f as u64)
        } else {
            None
        }
    })
}

/// Reasoning tokens: prefer `usage.completion_tokens_details.reasoning_tokens`, then
/// `usage.reasoning_tokens`.
fn reasoning_tokens(usage: &Value) -> Option<u64> {
    if let Some(v) = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
    {
        if let Some(n) = num_u64(v) {
            return Some(n);
        }
    }
    num_u64(&usage["reasoning_tokens"])
}

fn client_index(client: &str) -> usize {
    match client {
        "opencode" => 0,
        "claude" => 1,
        "curl" => 2,
        _ => 3,
    }
}

fn status_class(status: u16) -> usize {
    match status {
        200..=299 => 0,
        400..=499 => 1,
        500..=599 => 2,
        _ => 3,
    }
}

// ---------------------------------------------------------------------------------------------
// Tests.
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    /// Serializes the tests that touch process-wide state (metrics + ring) so they never race each
    /// other. Token/timing tests below only use private methods and never mutate globals.
    static GUARD: Mutex<()> = Mutex::new(());

    /// A clock driven from outside, so TTFT/decode maths can be tested without sleeping.
    struct TestClock {
        now: Arc<AtomicU64>,
        epoch: u64,
    }

    impl Clock for TestClock {
        fn now_ms(&self) -> u64 {
            self.now.load(Ordering::Relaxed)
        }
        fn epoch_ms(&self) -> u64 {
            self.epoch
        }
    }

    fn observer(now: &Arc<AtomicU64>, epoch: u64, id: &str, stream: bool) -> Observer {
        let clock = TestClock {
            now: now.clone(),
            epoch,
        };
        Observer::with_clock(
            id.to_string(),
            "opencode",
            "test-model".to_string(),
            "/v1/chat/completions".to_string(),
            stream,
            Box::new(clock),
        )
    }

    #[cfg(test)]
    fn reset_metrics() {
        for row in REQUEST_TOTAL.iter() {
            for cell in row.iter() {
                cell.store(0, Ordering::Relaxed);
            }
        }
        PROMPT_TOKENS.store(0, Ordering::Relaxed);
        COMPLETION_TOKENS.store(0, Ordering::Relaxed);
        REASONING_TOKENS.store(0, Ordering::Relaxed);
        STRIPPED_TAGS.store(0, Ordering::Relaxed);
        RETRIES.store(0, Ordering::Relaxed);
        TTFT_SUM.store(0, Ordering::Relaxed);
        TTFT_COUNT.store(0, Ordering::Relaxed);
        DECODE_SUM.store(0.0, Ordering::Relaxed);
        DECODE_COUNT.store(0, Ordering::Relaxed);
        MS_SUM.store(0, Ordering::Relaxed);
        MS_COUNT.store(0, Ordering::Relaxed);
        RING.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    #[test]
    fn usage_from_final_empty_choices_chunk() {
        let now = Arc::new(AtomicU64::new(1000));
        let mut o = observer(&now, 0, "r1", true);
        o.on_delta(&json!({"choices":[{"delta":{"content":"hello"}}]}));
        // The engine's final chunk often carries usage with an empty choices array.
        o.on_delta(&json!({
            "choices": [],
            "usage": {"prompt_tokens": 7, "completion_tokens": 12, "total_tokens": 19}
        }));
        let r = o.resolve_tokens();
        assert_eq!(r.prompt, 7);
        assert_eq!(r.completion, 12);
        assert_eq!(r.reasoning, 0);
        assert_eq!(r.src, "usage");
    }

    #[test]
    fn usage_takes_last_non_null_value() {
        let now = Arc::new(AtomicU64::new(0));
        let mut o = observer(&now, 0, "r1", true);
        o.on_delta(&json!({"usage": {"completion_tokens": 10}}));
        o.on_delta(&json!({"usage": {"completion_tokens": 20}}));
        assert_eq!(o.resolve_tokens().completion, 20);
    }

    #[test]
    fn reasoning_tokens_from_both_spellings() {
        let now = Arc::new(AtomicU64::new(0));

        let mut details = observer(&now, 0, "a", true);
        details.on_delta(&json!({
            "choices": [],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2,
                      "completion_tokens_details": {"reasoning_tokens": 3}}
        }));
        assert_eq!(details.resolve_tokens().reasoning, 3);

        let mut top = observer(&now, 0, "b", true);
        top.on_delta(&json!({
            "choices": [],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "reasoning_tokens": 4}
        }));
        assert_eq!(top.resolve_tokens().reasoning, 4);
    }

    #[test]
    fn estimate_fallback_when_usage_absent() {
        let now = Arc::new(AtomicU64::new(0));
        let mut o = observer(&now, 0, "r1", true);
        // 8 content chars + 3 reasoning chars -> ceil(11/4) = 3 completion tokens;
        // 3 reasoning chars -> ceil(3/4) = 1 reasoning token.
        o.on_delta(&json!({
            "choices": [{"delta": {"content": "12345678", "reasoning_content": "abc"}}]
        }));
        let r = o.resolve_tokens();
        assert_eq!(r.prompt, 0);
        assert_eq!(r.completion, 3);
        assert_eq!(r.reasoning, 1);
        assert_eq!(r.src, "estimated");
    }

    #[test]
    fn ttft_and_decode_tps_with_injected_timestamps() {
        let now = Arc::new(AtomicU64::new(1000));
        let mut o = observer(&now, 0, "r1", true);

        now.store(1050, Ordering::Relaxed);
        o.on_delta(&json!({"choices":[{"delta":{"content":"a"}}]}));

        now.store(1100, Ordering::Relaxed);
        o.on_delta(&json!({"choices":[{"delta":{"content":"b"}}]}));

        o.on_delta(&json!({"choices":[], "usage":{"completion_tokens":3}}));

        let (ms, ttft, decode) = o.timings();
        assert_eq!(ttft, 50);
        assert_eq!(ms, 100);
        assert!((decode - 40.0).abs() < 1e-9, "decode={decode}");
    }

    #[test]
    fn decode_tps_zero_with_one_token_or_no_interval() {
        // One token -> fewer than 2, decode must be zero.
        let now = Arc::new(AtomicU64::new(0));
        let mut o = observer(&now, 0, "r1", true);
        now.store(10, Ordering::Relaxed);
        o.on_delta(&json!({"choices":[{"delta":{"content":"x"}}]}));
        o.on_delta(&json!({"choices":[], "usage":{"completion_tokens":1}}));
        assert_eq!(o.timings().2, 0.0);

        // No output at all -> zero too.
        let now = Arc::new(AtomicU64::new(0));
        let o = observer(&now, 0, "r2", true);
        assert_eq!(o.timings().2, 0.0);
    }

    #[test]
    fn first_output_token_includes_tool_calls() {
        let now = Arc::new(AtomicU64::new(0));
        let mut o = observer(&now, 0, "r1", true);
        now.store(25, Ordering::Relaxed);
        // No text, only a tool call: this still counts as the first output token.
        o.on_delta(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"f","arguments":""}}]}}]}));
        assert_eq!(o.timings().1, 25);
    }

    #[test]
    fn on_body_parses_non_stream_chat_completion() {
        let now = Arc::new(AtomicU64::new(0));
        let mut o = observer(&now, 0, "r1", false);
        o.on_body(br#"{"choices":[{"message":{"content":"hi","reasoning_content":"think"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":5,"total_tokens":7,"completion_tokens_details":{"reasoning_tokens":9}}}"#);
        let r = o.resolve_tokens();
        assert_eq!(r.prompt, 2);
        assert_eq!(r.completion, 5);
        assert_eq!(r.reasoning, 9);
        assert_eq!(r.src, "usage");
    }

    #[test]
    fn on_body_legacy_completion_text() {
        let now = Arc::new(AtomicU64::new(0));
        let mut o = observer(&now, 0, "r1", false);
        o.on_body(br#"{"choices":[{"text":"hello world"}]}"#); // 11 chars -> 3 tokens
        assert_eq!(o.resolve_tokens().completion, 3);
    }

    #[test]
    fn on_body_ignores_invalid_json_without_panicking() {
        let now = Arc::new(AtomicU64::new(0));
        let mut o = observer(&now, 0, "r1", false);
        o.on_body(b"this is not json");
        o.on_body(b"");
        o.on_body(b"null");
        let r = o.resolve_tokens();
        assert_eq!(r.prompt, 0);
        assert_eq!(r.completion, 0);
        assert_eq!(r.reasoning, 0);
        assert_eq!(r.src, "estimated");
    }

    #[test]
    fn metrics_contain_expected_names_and_zero_baseline_is_valid() {
        let _g = GUARD.lock().unwrap_or_else(|p| p.into_inner());
        reset_metrics();

        let text = render_metrics();
        for name in [
            "ie_sidecar_requests_total",
            "ie_sidecar_prompt_tokens_total",
            "ie_sidecar_completion_tokens_total",
            "ie_sidecar_reasoning_tokens_total",
            "ie_sidecar_stripped_tags_total",
            "ie_sidecar_retries_total",
            "ie_sidecar_ttft_ms_sum",
            "ie_sidecar_ttft_ms_count",
            "ie_sidecar_decode_tps_sum",
            "ie_sidecar_decode_tps_count",
            "ie_sidecar_request_ms_sum",
            "ie_sidecar_request_ms_count",
        ] {
            assert!(text.contains(name), "missing metric name: {name}");
        }

        // A fresh process renders valid text with zeroed counters.
        assert!(text.contains("ie_sidecar_prompt_tokens_total 0\n"));
        assert!(text.contains("ie_sidecar_completion_tokens_total 0\n"));
        assert!(text.contains("ie_sidecar_reasoning_tokens_total 0\n"));
        assert!(text.contains("ie_sidecar_stripped_tags_total 0\n"));
        assert!(text.contains("ie_sidecar_retries_total 0\n"));
        assert!(text.contains("ie_sidecar_ttft_ms_sum 0\n"));
        assert!(text.contains("ie_sidecar_ttft_ms_count 0\n"));
        assert!(text.contains("ie_sidecar_decode_tps_sum 0\n"));
        assert!(text.contains("ie_sidecar_decode_tps_count 0\n"));
        assert!(text.contains("ie_sidecar_request_ms_sum 0\n"));
        assert!(text.contains("ie_sidecar_request_ms_count 0\n"));
        // No requests yet -> no label samples for requests_total.
        assert!(!text.contains("ie_sidecar_requests_total{"));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn ring_buffer_newest_first_and_limit_clamping() {
        let _g = GUARD.lock().unwrap_or_else(|p| p.into_inner());
        reset_metrics();

        for i in 0..3u64 {
            let now = Arc::new(AtomicU64::new(0));
            let mut o = observer(&now, 1_700_000_000_000 + i, &format!("req-{i}"), true);
            o.on_response(200);
            o.finish();
        }

        let parsed: Vec<Value> = serde_json::from_str(&recent_requests_json(2)).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["id"], "req-2");
        assert_eq!(parsed[1]["id"], "req-1");
        assert_eq!(parsed[0]["at_ms"], 1_700_000_000_002u64);
        assert_eq!(parsed[0]["tokens_src"], "estimated");

        // Clamping: 0 -> 1 entry; huge -> at most what is in the ring (3).
        let one: Vec<Value> = serde_json::from_str(&recent_requests_json(0)).unwrap();
        assert_eq!(one.len(), 1);
        let all: Vec<Value> = serde_json::from_str(&recent_requests_json(9999)).unwrap();
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn concurrent_finish_does_not_panic() {
        let _g = GUARD.lock().unwrap_or_else(|p| p.into_inner());
        reset_metrics();

        let handles: Vec<_> = (0..16)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..50 {
                        let now = Arc::new(AtomicU64::new(0));
                        let mut o = observer(&now, 1_700_000_000_000, "c", true);
                        o.on_response(200);
                        o.on_delta(&json!({"choices":[{"delta":{"content":"x"}}]}));
                        o.finish();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("observer thread panicked");
        }

        // 16 * 50 = 800 requests; the ring must hold only the last 200.
        let ring = RING.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(ring.len(), 200);
        drop(ring);

        // Metrics must still render without panicking.
        let text = render_metrics();
        assert!(text.contains("ie_sidecar_requests_total{client=\"opencode\",status=\"2xx\"} 800"));
    }
}
