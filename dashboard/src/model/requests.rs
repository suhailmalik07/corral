//! Parsing of the sidecar's request ring (`GET /requests?limit=N`).
//!
//! The objects are parsed defensively: the observability module is being written
//! in parallel, so every field has a sensible default and `status` accepts either
//! a numeric HTTP code (`200`) or a bucket string (`"2xx"`).

use serde_json::Value;

/// Coarse status category used for table colours and grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusClass {
    Success,
    ClientError,
    ServerError,
    /// The sidecar could not reach the engine (`status="err"`).
    Error,
    Unknown,
}

/// One finished request as reported by the sidecar.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestRecord {
    pub id: String,
    pub client: String,
    pub model: String,
    pub path: String,
    pub stream: bool,
    /// Raw status as reported: `"200"` or `"2xx"` or `"err"`.
    pub status: String,
    pub ms: f64,
    pub ttft_ms: f64,
    pub decode_tps: f64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub retries: u64,
    pub stripped: u64,
    /// Unix epoch milliseconds.
    pub at_ms: u64,
}

impl RequestRecord {
    pub fn status_class(&self) -> StatusClass {
        let s = self.status.trim();
        if s.eq_ignore_ascii_case("err") {
            return StatusClass::Error;
        }
        if let Ok(code) = s.parse::<u16>() {
            return match code {
                200..=299 => StatusClass::Success,
                400..=499 => StatusClass::ClientError,
                500..=599 => StatusClass::ServerError,
                _ => StatusClass::Unknown,
            };
        }
        if s.starts_with('2') {
            StatusClass::Success
        } else if s.starts_with('4') {
            StatusClass::ClientError
        } else if s.starts_with('5') {
            StatusClass::ServerError
        } else {
            StatusClass::Unknown
        }
    }

    /// A stable short id (first 8 chars) for the table.
    pub fn short_id(&self) -> String {
        self.id.chars().take(8).collect()
    }

    /// Prompt-processing time in milliseconds.
    ///
    /// The sidecar reports time-to-first-token, which is the best available
    /// proxy for prefill time: on a local engine it is dominated by prompt
    /// processing. Returns `None` when no first token was observed.
    pub fn prompt_ms(&self) -> Option<f64> {
        (self.ttft_ms > 0.0).then_some(self.ttft_ms)
    }

    /// Prompt-processing rate in tokens/s (`prompt_tokens / prompt_ms`).
    pub fn prompt_tps(&self) -> Option<f64> {
        let secs = self.prompt_ms()? / 1000.0;
        (self.prompt_tokens > 0 && secs > 0.0).then(|| self.prompt_tokens as f64 / secs)
    }
}

/// Parse a `GET /requests` JSON array body (newest first).
///
/// Returns an empty vec for `null`/empty bodies, and an `Err` only when the body
/// is not a JSON array at all.
pub fn parse_json(text: &str) -> Result<Vec<RequestRecord>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("requests: invalid JSON: {e}"))?;
    // `null` (an empty ring serialized as JSON null) is valid and means "no
    // requests yet".
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = value.as_array() else {
        return Err("requests: expected a JSON array".to_string());
    };
    Ok(arr.iter().filter_map(RequestRecord::from_value).collect())
}

impl RequestRecord {
    fn from_value(v: &Value) -> Option<RequestRecord> {
        let obj = v.as_object()?;
        let id = str(obj.get("id"));
        if id.is_empty() {
            return None;
        }
        Some(RequestRecord {
            id,
            client: str(obj.get("client")),
            model: str(obj.get("model")),
            path: str(obj.get("path")),
            stream: obj.get("stream").and_then(Value::as_bool).unwrap_or(false),
            status: scalar(obj.get("status")),
            ms: f64_val(obj.get("ms")),
            ttft_ms: f64_val(obj.get("ttft_ms")),
            decode_tps: f64_val(obj.get("decode_tps")),
            prompt_tokens: u64_val(obj.get("prompt_tokens")),
            completion_tokens: u64_val(obj.get("completion_tokens")),
            reasoning_tokens: u64_val(obj.get("reasoning_tokens")),
            retries: u64_val(obj.get("retries")),
            stripped: u64_val(obj.get("stripped")),
            at_ms: u64_val(obj.get("at_ms")),
        })
    }
}

fn str(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or_default().to_string()
}

/// A scalar as its string form (number or string).
fn scalar(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn u64_val(v: Option<&Value>) -> u64 {
    v.and_then(Value::as_u64)
        .or_else(|| v.and_then(Value::as_f64).map(|f| f as u64))
        .unwrap_or(0)
}

fn f64_val(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64)
        .or_else(|| v.and_then(Value::as_u64).map(|n| n as f64))
        .unwrap_or(0.0)
}

/// Median (p50) of the non-zero `ttft_ms` values, over the records in order.
///
/// Returns `None` if there are no usable samples.
pub fn p50_ms(records: &[RequestRecord]) -> Option<f64> {
    let mut vals: Vec<f64> = records
        .iter()
        .map(|r| r.ttft_ms)
        .filter(|v| *v > 0.0)
        .collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        Some(vals[mid])
    } else {
        Some((vals[mid - 1] + vals[mid]) / 2.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"[
      {"id":"ie-1a2b3c4d-1","client":"opencode","model":"qwen2.5-7b","path":"/v1/chat/completions","stream":true,"status":200,"ms":1234.5,"ttft_ms":210.0,"decode_tps":32.5,"prompt_tokens":512,"completion_tokens":300,"reasoning_tokens":120,"retries":0,"stripped":1,"at_ms":1700000000000},
      {"id":"ie-1a2b3c4d-2","client":"claude","model":"qwen2.5-7b","path":"/v1/messages","stream":true,"status":"4xx","ms":99.0,"ttft_ms":0,"decode_tps":0,"prompt_tokens":10,"completion_tokens":0,"reasoning_tokens":0,"retries":2,"stripped":0,"at_ms":1699999999000}
    ]"#;

    #[test]
    fn parses_array_newest_first() {
        let recs = parse_json(BODY).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].id, "ie-1a2b3c4d-1");
        assert_eq!(recs[0].client, "opencode");
        assert_eq!(recs[0].model, "qwen2.5-7b");
        assert_eq!(recs[0].completion_tokens, 300);
        assert_eq!(recs[0].reasoning_tokens, 120);
        assert_eq!(recs[0].decode_tps, 32.5);
        assert!(recs[0].stream);
    }

    #[test]
    fn numeric_and_bucket_status_are_classified() {
        let recs = parse_json(BODY).unwrap();
        assert_eq!(recs[0].status_class(), StatusClass::Success);
        assert_eq!(recs[1].status_class(), StatusClass::ClientError);
    }

    #[test]
    fn missing_fields_default() {
        let recs = parse_json(r#"[{"id":"x","status":500}]"#).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].client, "");
        assert_eq!(recs[0].completion_tokens, 0);
        assert_eq!(recs[0].status_class(), StatusClass::ServerError);
    }

    #[test]
    fn null_body_is_empty() {
        assert_eq!(parse_json("null").unwrap(), vec![]);
        assert_eq!(parse_json("[]").unwrap(), vec![]);
    }

    #[test]
    fn non_array_is_error() {
        assert!(parse_json(r#"{"error":"nope"}"#).is_err());
        assert!(parse_json("not json").is_err());
    }

    #[test]
    fn short_id_truncates_to_8() {
        let rec = parse_json(r#"[{"id":"ie-1a2b3c4d5e6f-7"}]"#).unwrap();
        assert_eq!(rec[0].short_id(), "ie-1a2b3");
    }

    #[test]
    fn prompt_processing_derives_from_ttft() {
        let recs = parse_json(
            r#"[{"id":"a","ttft_ms":200,"prompt_tokens":2400},
                {"id":"b","ttft_ms":0,"prompt_tokens":512},
                {"id":"c","ttft_ms":100,"prompt_tokens":0}]"#,
        )
        .unwrap();
        assert_eq!(recs[0].prompt_ms(), Some(200.0));
        assert_eq!(recs[0].prompt_tps(), Some(12_000.0));
        // No first token / no prompt tokens → unavailable, not a divide-by-zero.
        assert_eq!(recs[1].prompt_ms(), None);
        assert_eq!(recs[1].prompt_tps(), None);
        assert_eq!(recs[2].prompt_tps(), None);
    }

    #[test]
    fn p50_is_median_of_nonzero_ttft() {
        let recs = parse_json(
            r#"[{"id":"a","ttft_ms":100},{"id":"b","ttft_ms":300},{"id":"c","ttft_ms":200},{"id":"d","ttft_ms":0}]"#,
        )
        .unwrap();
        // non-zero vals: 100, 300, 200 -> sorted 100,200,300 -> median 200
        assert_eq!(p50_ms(&recs), Some(200.0));
        assert_eq!(p50_ms(&[]), None);
    }

    #[test]
    fn p50_even_count_averages_middle() {
        let recs = parse_json(r#"[{"id":"a","ttft_ms":100},{"id":"b","ttft_ms":300}]"#).unwrap();
        assert_eq!(p50_ms(&recs), Some(200.0));
    }
}
