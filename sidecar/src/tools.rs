//! Tool-call validation (HANDOVER-SIDECAR.md §3A item 2).
//!
//! The engine sometimes emits a tool call whose `function.name` is not in the request's `tools`, or
//! whose `arguments` string is not valid JSON. Such a call is useless to the client: it either fails
//! to parse or names a function the agent cannot run, and the agent loop stalls.
//!
//! This module buffers tool calls out of the stream, decides whether each one is usable, and turns
//! the unusable ones into plain text so the client always sees a well-formed response.
//!
//! Required public API (keep names; `main.rs` will be wired to them):
//!
//! - `ToolPolicy::from_request(&Value) -> ToolPolicy` — names offered by the client; a missing or
//!   empty `tools` array allows nothing.
//! - `ToolPolicy::allows(&self, name: &str) -> bool`
//! - `CallBuffer::new()`, `absorb_delta(&mut Map<String, Value>) -> bool`,
//!   `absorb_calls(&mut [Value])`, `is_empty()`, `resolve(self, &ToolPolicy) -> Resolved`
//! - `Resolved { valid: Vec<Value>, invalid_text: String, violations: u64 }`
//!
//! Nothing here counts tokens or touches the network.

use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

/// The set of function names the client offered in the request body's `tools` array.
pub struct ToolPolicy {
    names: HashSet<String>,
}

impl ToolPolicy {
    /// Read the request body's `tools` array.
    ///
    /// Accepts both the full OpenAI shape `{"type":"function","function":{"name":"x"}}` and a bare
    /// `{"function":{"name":"x"}}`; malformed entries are ignored. A missing, non-array, or empty
    /// `tools` array allows nothing, so every call resolves as invalid.
    pub fn from_request(body: &Value) -> ToolPolicy {
        let mut names = HashSet::new();
        if let Some(tools) = body.get("tools").and_then(Value::as_array) {
            for tool in tools {
                let Some(name) = tool
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                names.insert(name.to_string());
            }
        }
        ToolPolicy { names }
    }

    /// True if the client offered a tool with this exact name.
    pub fn allows(&self, name: &str) -> bool {
        self.names.contains(name)
    }
}

/// One tool call still being assembled from the stream.
struct PendingCall {
    index: u64,
    id: Option<String>,
    typ: String,
    name: String,
    /// Assembled arguments: string fragments concatenated in arrival order, or a serialisation of a
    /// value that arrived already parsed.
    args: String,
    /// True when `args` came from a parsed (non-string) value and is therefore already valid JSON.
    args_parsed: bool,
    /// True when an entry had an unusable shape and the whole call must be rejected.
    poisoned: bool,
}

impl PendingCall {
    fn new(index: u64) -> Self {
        Self {
            index,
            id: None,
            typ: "function".to_string(),
            name: String::new(),
            args: String::new(),
            args_parsed: false,
            poisoned: false,
        }
    }
}

/// Buffers tool calls out of a streaming or complete `tool_calls` payload, keyed by `index`.
pub struct CallBuffer {
    calls: BTreeMap<u64, PendingCall>,
}

impl Default for CallBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl CallBuffer {
    pub fn new() -> Self {
        Self {
            calls: BTreeMap::new(),
        }
    }

    /// Absorb a streaming delta. Any `tool_calls` entry is buffered and the key is removed from the
    /// delta; returns true if a `tool_calls` key was removed (and false, untouched, otherwise).
    pub fn absorb_delta(&mut self, delta: &mut Map<String, Value>) -> bool {
        let Some(calls) = delta.remove("tool_calls") else {
            return false;
        };
        match calls {
            Value::Array(arr) => self.absorb_calls(&arr),
            // Some engines send a single object rather than an array; absorb it as one entry.
            Value::Object(_) => self.absorb_calls(std::slice::from_ref(&calls)),
            // Anything else is malformed: mark a call invalid rather than dropping it silently.
            _ => self.poison(0),
        }
        true
    }

    /// Absorb a complete `tool_calls` array (non-streaming path). Same merge as [`absorb_delta`].
    ///
    /// Entries without an `index` fall back to their position in the array. That is what a
    /// non-streaming response looks like (OpenAI omits `index` there), and defaulting every entry to
    /// 0 would concatenate two parallel calls into one unusable call.
    ///
    /// [`absorb_delta`]: CallBuffer::absorb_delta
    pub fn absorb_calls(&mut self, calls: &[Value]) {
        for (position, entry) in calls.iter().enumerate() {
            self.absorb_entry(entry, position as u64);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    /// Finish the buffer: split the calls into valid tool calls and plain-text rejections.
    pub fn resolve(self, policy: &ToolPolicy) -> Resolved {
        let mut valid = Vec::new();
        let mut invalid_text = String::new();
        let mut violations = 0u64;

        for call in self.calls.into_values() {
            if call.poisoned {
                violations += 1;
                push_line(
                    &mut invalid_text,
                    "[tool call rejected: malformed tool call]",
                );
                continue;
            }

            let (args, args_ok) = assemble_args(&call);
            let name_ok = policy.allows(&call.name);

            if name_ok && args_ok {
                valid.push(render_call(&call, args));
                continue;
            }

            violations += 1;
            let line = if !name_ok {
                format!(
                    "[tool call rejected: unknown function \"{}\" — not in the request's tools]",
                    scrub(&call.name)
                )
            } else {
                format!(
                    "[tool call rejected: arguments for \"{}\" are not valid JSON]",
                    scrub(&call.name)
                )
            };
            let echo = echo_args(&call.args);
            if echo.is_empty() {
                push_line(&mut invalid_text, &line);
            } else {
                push_line(&mut invalid_text, &format!("{line} {echo}"));
            }
        }

        Resolved {
            valid,
            invalid_text,
            violations,
        }
    }

    fn absorb_entry(&mut self, entry: &Value, fallback_index: u64) {
        let Some(obj) = entry.as_object() else {
            self.poison(fallback_index);
            return;
        };
        let index = obj
            .get("index")
            .and_then(Value::as_u64)
            .unwrap_or(fallback_index);
        let call = self
            .calls
            .entry(index)
            .or_insert_with(|| PendingCall::new(index));

        if let Some(id) = obj.get("id").and_then(Value::as_str) {
            if !id.is_empty() && call.id.is_none() {
                call.id = Some(id.to_string());
            }
        }
        if let Some(t) = obj.get("type").and_then(Value::as_str) {
            if !t.is_empty() && call.typ == "function" {
                call.typ = t.to_string();
            }
        }
        if let Some(f) = obj.get("function").and_then(Value::as_object) {
            if let Some(name) = f.get("name").and_then(Value::as_str) {
                call.name.push_str(name);
            }
            if let Some(args) = f.get("arguments") {
                match args {
                    Value::String(s) => {
                        // A parsed value already arrived; appending fragments to it is suspicious,
                        // so drop the "already valid" hint and revalidate the assembled string.
                        if call.args_parsed {
                            call.args_parsed = false;
                        }
                        call.args.push_str(s);
                    }
                    other => {
                        // Object/array (or any non-string): serialise once, already valid JSON.
                        call.args = serde_json::to_string(other).unwrap_or_default();
                        call.args_parsed = true;
                    }
                }
            }
        }
    }

    fn poison(&mut self, index: u64) {
        self.calls
            .entry(index)
            .or_insert_with(|| PendingCall::new(index))
            .poisoned = true;
    }
}

/// The result of resolving a [`CallBuffer`]: usable tool calls plus a human-readable account of the
/// rejected ones.
pub struct Resolved {
    pub valid: Vec<Value>,
    pub invalid_text: String,
    pub violations: u64,
}

/// Assemble a call's `arguments` string and decide whether it is valid JSON.
///
/// Empty or missing arguments count as `{}`. Arguments that arrived already parsed are valid by
/// construction; otherwise the assembled string is checked by parsing it.
fn assemble_args(call: &PendingCall) -> (String, bool) {
    if call.args_parsed {
        (call.args.clone(), true)
    } else if call.args.is_empty() {
        ("{}".to_string(), true)
    } else {
        let ok = serde_json::from_str::<Value>(&call.args).is_ok();
        (call.args.clone(), ok)
    }
}

/// Render a valid call in OpenAI `tool_calls` shape, with the assembled arguments byte-identical to
/// what the engine sent (no re-formatting or re-ordering).
fn render_call(call: &PendingCall, args: String) -> Value {
    let mut obj = Map::new();
    obj.insert("index".to_string(), Value::from(call.index));
    if let Some(id) = &call.id {
        obj.insert("id".to_string(), Value::from(id.clone()));
    }
    obj.insert("type".to_string(), Value::from(call.typ.clone()));

    let mut func = Map::new();
    func.insert("name".to_string(), Value::from(call.name.clone()));
    func.insert("arguments".to_string(), Value::from(args));
    obj.insert("function".to_string(), Value::Object(func));

    Value::Object(obj)
}

/// Append one rejection line, separating multiple rejections with a newline.
fn push_line(out: &mut String, line: &str) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(line);
}

/// The echoed arguments for a rejection message: scrubbed of any `<|` opener and truncated.
fn echo_args(args: &str) -> String {
    truncate(&scrub(args), 500)
}

/// Remove any `<|` tag opener so a rejection message never leaks a control token to the client.
fn scrub(s: &str) -> String {
    s.replace("<|", "")
}

/// Truncate to roughly `max_chars` characters, appending an ellipsis when anything was dropped.
fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A delta map whose only key is `tool_calls`.
    fn delta(calls: Value) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("tool_calls".to_string(), calls);
        m
    }

    /// A policy offering the given names, built through the full `{"type":"function",...}` shape.
    fn policy(names: &[&str]) -> ToolPolicy {
        let tools: Vec<Value> = names
            .iter()
            .map(|n| json!({"type":"function","function":{"name": n}}))
            .collect();
        ToolPolicy::from_request(&json!({ "tools": tools }))
    }

    #[test]
    fn valid_single_call() {
        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 0, "id": "call_1", "type": "function",
             "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}
        ]));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 0);
        assert_eq!(res.invalid_text, "");
        assert_eq!(res.valid.len(), 1);
        assert_eq!(res.valid[0]["index"].as_u64(), Some(0));
        assert_eq!(res.valid[0]["id"].as_str(), Some("call_1"));
        assert_eq!(res.valid[0]["type"].as_str(), Some("function"));
        assert_eq!(
            res.valid[0]["function"]["name"].as_str(),
            Some("get_weather")
        );
        assert_eq!(
            res.valid[0]["function"]["arguments"].as_str(),
            Some(r#"{"city":"Paris"}"#)
        );
    }

    #[test]
    fn two_parallel_calls() {
        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 1, "id": "call_b", "function": {"name": "get_forecast", "arguments": "{\"days\":3}"}},
            {"index": 0, "id": "call_a", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}
        ]));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy(&["get_weather", "get_forecast"]));
        assert_eq!(res.violations, 0);
        assert_eq!(res.valid.len(), 2);
        // index order, not arrival order
        assert_eq!(res.valid[0]["index"].as_u64(), Some(0));
        assert_eq!(
            res.valid[0]["function"]["name"].as_str(),
            Some("get_weather")
        );
        assert_eq!(res.valid[1]["index"].as_u64(), Some(1));
        assert_eq!(
            res.valid[1]["function"]["name"].as_str(),
            Some("get_forecast")
        );
    }

    #[test]
    fn non_streaming_calls_without_index_stay_separate() {
        // A non-stream response omits `index`: position must key the calls, not everything at 0.
        let mut buf = CallBuffer::new();
        buf.absorb_calls(&[
            json!({"id": "call_a", "type": "function",
                   "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}),
            json!({"id": "call_b", "type": "function",
                   "function": {"name": "get_forecast", "arguments": "{\"days\":3}"}}),
        ]);

        let res = buf.resolve(&policy(&["get_weather", "get_forecast"]));
        assert_eq!(res.violations, 0);
        assert_eq!(res.valid.len(), 2);
        assert_eq!(
            res.valid[0]["function"]["name"].as_str(),
            Some("get_weather")
        );
        assert_eq!(
            res.valid[0]["function"]["arguments"].as_str(),
            Some(r#"{"city":"Paris"}"#)
        );
        assert_eq!(
            res.valid[1]["function"]["name"].as_str(),
            Some("get_forecast")
        );
        assert_eq!(res.valid[1]["index"].as_u64(), Some(1));
    }

    #[test]
    fn arguments_split_across_three_deltas() {
        let mut buf = CallBuffer::new();

        let mut d1 = delta(json!([
            {"index": 0, "id": "call_1", "function": {"name": "get_weather", "arguments": "{\"ci"}}
        ]));
        assert!(buf.absorb_delta(&mut d1));
        let mut d2 = delta(json!([
            {"index": 0, "function": {"arguments": "ty\":\"Par"}}
        ]));
        assert!(buf.absorb_delta(&mut d2));
        let mut d3 = delta(json!([
            {"index": 0, "function": {"arguments": "is\"}"}}
        ]));
        assert!(buf.absorb_delta(&mut d3));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 0);
        assert_eq!(res.valid.len(), 1);
        assert_eq!(
            res.valid[0]["function"]["arguments"].as_str(),
            Some(r#"{"city":"Paris"}"#)
        );
    }

    #[test]
    fn name_split_across_deltas() {
        let mut buf = CallBuffer::new();

        let mut d1 = delta(json!([
            {"index": 0, "id": "call_1", "function": {"name": "get_"}}
        ]));
        assert!(buf.absorb_delta(&mut d1));
        let mut d2 = delta(json!([
            {"index": 0, "function": {"name": "weather", "arguments": "{\"city\":\"Paris\"}"}}
        ]));
        assert!(buf.absorb_delta(&mut d2));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 0);
        assert_eq!(res.valid.len(), 1);
        assert_eq!(
            res.valid[0]["function"]["name"].as_str(),
            Some("get_weather")
        );
    }

    #[test]
    fn unknown_function_becomes_text() {
        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 0, "id": "call_1", "function": {"name": "get_forecast", "arguments": "{\"city\":\"Paris\"}"}}
        ]));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 1);
        assert!(res.valid.is_empty());
        assert_eq!(
            res.invalid_text,
            "[tool call rejected: unknown function \"get_forecast\" — not in the request's tools] {\"city\":\"Paris\"}"
        );
    }

    #[test]
    fn malformed_json_becomes_text() {
        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 0, "id": "call_1", "function": {"name": "get_weather", "arguments": "{\"city\":"}}
        ]));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 1);
        assert!(res.valid.is_empty());
        assert_eq!(
            res.invalid_text,
            "[tool call rejected: arguments for \"get_weather\" are not valid JSON] {\"city\":"
        );
    }

    #[test]
    fn empty_arguments_become_empty_object() {
        // missing arguments entirely
        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 0, "id": "call_1", "function": {"name": "get_weather"}}
        ]));
        assert!(buf.absorb_delta(&mut d));
        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 0);
        assert_eq!(res.valid[0]["function"]["arguments"].as_str(), Some("{}"));

        // explicitly empty arguments
        let mut buf2 = CallBuffer::new();
        let mut d2 = delta(json!([
            {"index": 0, "id": "call_1", "function": {"name": "get_weather", "arguments": ""}}
        ]));
        assert!(buf2.absorb_delta(&mut d2));
        let res2 = buf2.resolve(&policy(&["get_weather"]));
        assert_eq!(res2.violations, 0);
        assert_eq!(res2.valid[0]["function"]["arguments"].as_str(), Some("{}"));
    }

    #[test]
    fn request_without_tools_rejects_everything() {
        let policy = ToolPolicy::from_request(&json!({"model": "inkling2-mini"}));
        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 0, "id": "call_1", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}
        ]));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy);
        assert_eq!(res.violations, 1);
        assert!(res.valid.is_empty());
        assert!(res.invalid_text.contains("unknown function"));
    }

    #[test]
    fn absorb_without_tool_calls_is_a_noop() {
        let mut buf = CallBuffer::new();
        let mut d = json!({"content": "hello"}).as_object().unwrap().clone();
        assert!(!buf.absorb_delta(&mut d));
        assert!(buf.is_empty());
        assert_eq!(d.get("content").and_then(Value::as_str), Some("hello"));
    }

    #[test]
    fn arguments_round_trip_exactly() {
        let args = r#"{"city":"Paris","units":"metric","nested":{"a":[1,2,3]}}"#;
        let (left, right) = args.split_at(10);
        let mut buf = CallBuffer::new();

        let mut d1 = delta(json!([
            {"index": 0, "id": "call_1", "function": {"name": "get_weather", "arguments": left}}
        ]));
        assert!(buf.absorb_delta(&mut d1));
        let mut d2 = delta(json!([
            {"index": 0, "function": {"arguments": right}}
        ]));
        assert!(buf.absorb_delta(&mut d2));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 0);
        assert_eq!(res.valid[0]["function"]["arguments"].as_str(), Some(args));
    }

    #[test]
    fn unknown_extra_fields_do_not_crash() {
        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 0, "id": "call_1", "type": "function", "foo": "bar", "weird": [1, 2, 3],
             "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}", "extra": 123}}
        ]));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 0);
        assert_eq!(res.valid.len(), 1);
        assert_eq!(
            res.valid[0]["function"]["name"].as_str(),
            Some("get_weather")
        );
    }

    #[test]
    fn policy_accepts_bare_function_entries() {
        let p = ToolPolicy::from_request(&json!({
            "tools": [
                {"function": {"name": "get_weather"}},
                {"type": "function", "function": {"name": "get_forecast"}},
                {"type": "function"},
                "junk",
                {"name": "not_nested"}
            ]
        }));
        assert!(p.allows("get_weather"));
        assert!(p.allows("get_forecast"));
        assert!(!p.allows("other"));
    }

    #[test]
    fn parsed_object_arguments_are_accepted() {
        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 0, "id": "call_1", "function": {"name": "get_weather", "arguments": {"city": "Paris", "units": "metric"}}}
        ]));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 0);
        assert_eq!(
            res.valid[0]["function"]["arguments"].as_str(),
            Some(r#"{"city":"Paris","units":"metric"}"#)
        );
    }

    #[test]
    fn multiple_rejections_are_newline_separated() {
        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 0, "id": "a", "function": {"name": "bad_fn", "arguments": "{\"x\":1}"}},
            {"index": 1, "id": "b", "function": {"name": "get_weather", "arguments": "{\"x\":"}}
        ]));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 2);
        assert!(res.valid.is_empty());
        let lines: Vec<&str> = res.invalid_text.split('\n').collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("unknown function \"bad_fn\""));
        assert!(lines[1].contains("not valid JSON"));
    }

    #[test]
    fn rejected_echo_never_contains_tag_opener_and_is_truncated() {
        let mut args = String::from("{\"city\":\"");
        args.push_str("<|content_thinking|>");
        args.push_str(&"x".repeat(600));

        let mut buf = CallBuffer::new();
        let mut d = delta(json!([
            {"index": 0, "id": "a", "function": {"name": "get_weather", "arguments": args}}
        ]));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 1);
        assert!(!res.invalid_text.contains("<|"));
        assert!(
            res.invalid_text.len() < 700,
            "unexpected length {}",
            res.invalid_text.len()
        );
    }

    #[test]
    fn malformed_container_is_rejected_not_dropped() {
        let mut buf = CallBuffer::new();
        // tool_calls present but not an array of objects: must not be dropped silently.
        let mut d = delta(json!("nonsense"));
        assert!(buf.absorb_delta(&mut d));

        let res = buf.resolve(&policy(&["get_weather"]));
        assert_eq!(res.violations, 1);
        assert!(res.valid.is_empty());
        assert!(res.invalid_text.contains("malformed tool call"));
    }
}
