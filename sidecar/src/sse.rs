//! SSE sanitizer: removes Inkling control tokens that leak into `content` / `reasoning_content`.
//!
//! `serve.c`'s Inkling streaming parser occasionally loses sync after a malformed turn and emits
//! tags like `<|content_thinking|>` as ordinary text; the client then renders them and the agent
//! loop breaks. This module strips the known tags, tolerates a tag split across two deltas (and
//! across network chunk boundaries), and never touches tool-call `arguments` — JSON or code in a
//! tool call may legitimately contain `<|`.

use serde_json::{json, Value};

/// The tags the engine can leak. Anything else is left alone.
pub const CONTROL_TAGS: [&str; 8] = [
    "content_thinking",
    "content_text",
    "content_invoke_tool_json",
    "content_invoke_tool_text",
    "content_tool_error",
    "message_model",
    "end_message",
    "content_model_end_sampling",
];

/// Fields whose text is deduplicated across chunks and stripped. Tool-call arguments are not here.
const STRIPPED_FIELDS: [&str; 2] = ["content", "reasoning_content"];

/// True if `rest` (which starts with `<|` and has no closing `|>` yet) can still grow into a known tag.
fn is_tag_prefix(rest: &str) -> bool {
    let name = &rest[2..]; // safe: caller guarantees the "<|" prefix
    CONTROL_TAGS.iter().any(|t| t.starts_with(name))
}

/// Removes known control tags from a text stream, holding back a partial tag at the end so it can be
/// completed by the next chunk.
#[derive(Default)]
pub struct TagStripper {
    pending: String,
    stripped: u64,
}

impl TagStripper {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the next piece of text; returns the part that is safe to emit now.
    pub fn feed(&mut self, text: &str) -> String {
        let mut s = std::mem::take(&mut self.pending);
        s.push_str(text);
        let mut out = String::with_capacity(s.len());
        let mut i = 0;

        while i < s.len() {
            match s[i..].find("<|") {
                None => {
                    // A trailing '<' may be the start of a tag split across deltas.
                    if s[i..].ends_with('<') {
                        out.push_str(&s[i..s.len() - 1]);
                        self.pending.push('<');
                    } else {
                        out.push_str(&s[i..]);
                    }
                    i = s.len();
                }
                Some(rel) => {
                    let at = i + rel;
                    out.push_str(&s[i..at]);
                    let rest = &s[at..];
                    match rest[2..].find("|>") {
                        Some(end) => {
                            let total = 2 + end + 2;
                            let name = &rest[2..2 + end];
                            if CONTROL_TAGS.contains(&name) {
                                self.stripped += 1;
                            } else {
                                out.push_str(&rest[..total]); // unknown tag: keep it verbatim
                            }
                            i = at + total;
                        }
                        None if is_tag_prefix(rest) => {
                            self.pending.push_str(rest); // wait for the rest of the tag
                            i = s.len();
                        }
                        None => {
                            out.push_str(rest); // cannot become a known tag
                            i = s.len();
                        }
                    }
                }
            }
        }
        out
    }

    /// Text still held back (a stream that ended mid-tag).
    pub fn take_pending(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }

    pub fn stripped(&self) -> u64 {
        self.stripped
    }
}

/// One-shot strip, for non-streaming bodies.
pub fn strip_tags(text: &str) -> (String, u64) {
    let mut s = TagStripper::new();
    let mut out = s.feed(text);
    out.push_str(&s.take_pending());
    (out, s.stripped())
}

/// Streaming SSE transformer. Feed raw upstream bytes, get sanitized SSE bytes back; call [`finish`]
/// once the upstream stream ends.
///
/// [`finish`]: SseSanitizer::finish
pub struct SseSanitizer {
    buf: Vec<u8>,             // bytes of the current, not-yet-terminated line
    event: Vec<Vec<u8>>,      // complete lines of the current event
    fields: [TagStripper; 2], // parallel to STRIPPED_FIELDS
    last: Option<Value>,      // last chunk with choices, to build flush events
    flushed: bool,
}

impl Default for SseSanitizer {
    fn default() -> Self {
        Self::new()
    }
}

impl SseSanitizer {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            event: Vec::new(),
            fields: [TagStripper::new(), TagStripper::new()],
            last: None,
            flushed: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.push_with(chunk, &mut |_| false)
    }

    /// Like [`push`], but runs `hook` over every complete SSE event whose single `data:` payload
    /// parses as a JSON object. The hook mutates the value in place and returns `true` when it
    /// changed it; a `true` return counts as "changed" for the passthrough-vs-re-encode decision,
    /// so the re-encoded event is emitted with the hook's edits.
    ///
    /// [`push`]: SseSanitizer::push
    pub fn push_with(&mut self, chunk: &[u8], hook: &mut dyn FnMut(&mut Value) -> bool) -> Vec<u8> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=nl).collect();
            line.pop(); // '\n'
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                if self.event.is_empty() {
                    continue; // stray blank line between events
                }
                let event = std::mem::take(&mut self.event);
                out.extend(self.render(event, hook));
            } else {
                self.event.push(line);
            }
        }
        out
    }

    /// Flush anything held back (a stream that ended mid-tag, or a missing `[DONE]`).
    pub fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            out.extend_from_slice(&rest); // incomplete line, forward verbatim
        }
        if !self.event.is_empty() {
            let event = std::mem::take(&mut self.event);
            out.extend(self.render(event, &mut |_| false));
        }
        out.extend(self.flush_pending());
        out
    }

    pub fn stripped(&self) -> u64 {
        self.fields.iter().map(TagStripper::stripped).sum()
    }

    /// Emit held-back text as one extra chunk before `[DONE]` / at end of stream.
    fn flush_pending(&mut self) -> Vec<u8> {
        if self.flushed {
            return Vec::new();
        }
        self.flushed = true;
        let mut out = Vec::new();
        for (i, field) in STRIPPED_FIELDS.iter().enumerate() {
            let pending = self.fields[i].take_pending();
            if pending.is_empty() {
                continue;
            }
            let chunk = match self.last.clone() {
                Some(mut v) => {
                    v["choices"] = json!([{ "index": 0, "delta": { *field: pending }, "finish_reason": null }]);
                    v
                }
                None => json!({
                    "object": "chat.completion.chunk",
                    "choices": [{ "index": 0, "delta": { *field: pending }, "finish_reason": null }]
                }),
            };
            out.extend_from_slice(format!("data: {chunk}\n\n").as_bytes());
        }
        out
    }

    fn render(&mut self, lines: Vec<Vec<u8>>, hook: &mut dyn FnMut(&mut Value) -> bool) -> Vec<u8> {
        // Exactly one `data:` line is expected; anything else is forwarded untouched.
        let mut data_idx = None;
        for (i, line) in lines.iter().enumerate() {
            if line.starts_with(b"data:") {
                if data_idx.is_some() {
                    return passthrough(&lines);
                }
                data_idx = Some(i);
            }
        }
        let Some(idx) = data_idx else {
            return passthrough(&lines);
        };
        let payload = trim_ascii(&lines[idx][5..]);
        if payload == b"[DONE]" {
            let mut out = self.flush_pending();
            out.extend(passthrough(&lines));
            return out;
        }
        let Ok(mut value) = serde_json::from_slice::<Value>(payload) else {
            return passthrough(&lines);
        };

        let mut changed = self.sanitize_value(&mut value);
        if value.is_object() && hook(&mut value) {
            changed = true;
        }
        if changed {
            // Flush events reuse the last chunk's `id`/`model`/`object`. Capture it *after* the
            // hook runs, and never with `tool_calls`: otherwise a held-back text flush could
            // re-emit tool calls the hook has already buffered.
            let mut meta = value.clone();
            strip_tool_calls(&mut meta);
            self.last = Some(meta);
        }
        if !changed {
            return passthrough(&lines);
        }

        let encoded = serde_json::to_string(&value).expect("value is serializable");
        let mut out = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if i == idx {
                out.extend_from_slice(b"data: ");
                out.extend_from_slice(encoded.as_bytes());
            } else {
                out.extend_from_slice(line);
            }
            out.push(b'\n');
        }
        out.push(b'\n');
        out
    }

    /// Strip tags in `choices[].delta.{content,reasoning_content}`. Returns true if anything changed.
    fn sanitize_value(&mut self, value: &mut Value) -> bool {
        let has_delta = value
            .get("choices")
            .and_then(Value::as_array)
            .map(|cs| cs.iter().any(|c| c.get("delta").is_some()))
            .unwrap_or(false);
        if has_delta {
            self.last = Some(value.clone()); // meta for flush events
        }

        let mut changed = false;
        let Self { fields, .. } = self;
        if let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) {
            for choice in choices {
                let Some(delta) = choice.get_mut("delta").and_then(Value::as_object_mut) else {
                    continue;
                };
                for (i, field) in STRIPPED_FIELDS.iter().enumerate() {
                    if let Some(Value::String(text)) = delta.get_mut(*field) {
                        let cleaned = fields[i].feed(text);
                        if &cleaned != text {
                            *text = cleaned;
                            changed = true;
                        }
                    }
                }
            }
        }
        changed
    }
}

/// Remove `tool_calls` from every choice's delta, so a flush event built from the last chunk never
/// re-emits tool calls a hook has already buffered.
fn strip_tool_calls(value: &mut Value) {
    if let Some(choices) = value.get_mut("choices").and_then(Value::as_array_mut) {
        for choice in choices {
            if let Some(delta) = choice.get_mut("delta").and_then(Value::as_object_mut) {
                delta.remove("tool_calls");
            }
        }
    }
}

fn passthrough(lines: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for line in lines {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.push(b'\n');
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN_TEXT: &str = include_str!("../tests/fixtures/clean-text.sse");
    const CLEAN_TOOL: &str = include_str!("../tests/fixtures/clean-tool.sse");
    const LEAK: &str = include_str!("../tests/fixtures/leak.sse");
    const TRUNCATED: &str = include_str!("../tests/fixtures/truncated-tag.sse");

    /// Run a fixture through the sanitizer, splitting the input into `chunk`-sized network chunks.
    fn run(fixture: &str, chunk: usize) -> (String, SseSanitizer) {
        let mut s = SseSanitizer::new();
        let mut out = Vec::new();
        for piece in fixture.as_bytes().chunks(chunk) {
            out.extend(s.push(piece));
        }
        out.extend(s.finish());
        (String::from_utf8(out).expect("utf-8 output"), s)
    }

    struct Seen {
        content: String,
        reasoning: String,
        arguments: Vec<String>,
        finish: Vec<String>,
        usage_chunks: usize,
        done: bool,
    }

    fn collect(sse: &str) -> Seen {
        let mut seen = Seen {
            content: String::new(),
            reasoning: String::new(),
            arguments: Vec::new(),
            finish: Vec::new(),
            usage_chunks: 0,
            done: false,
        };
        for line in sse.lines() {
            let Some(payload) = line.strip_prefix("data:") else {
                continue;
            };
            let payload = payload.trim();
            if payload == "[DONE]" {
                seen.done = true;
                continue;
            }
            let v: Value = serde_json::from_str(payload).expect("every data line is valid JSON");
            if v.get("usage").map(|u| !u.is_null()).unwrap_or(false)
                && v["choices"]
                    .as_array()
                    .map(|c| c.is_empty())
                    .unwrap_or(false)
            {
                seen.usage_chunks += 1;
            }
            for choice in v["choices"].as_array().into_iter().flatten() {
                if let Some(f) = choice.get("finish_reason").and_then(Value::as_str) {
                    seen.finish.push(f.to_string());
                }
                let Some(delta) = choice.get("delta") else {
                    continue;
                };
                if let Some(t) = delta.get("content").and_then(Value::as_str) {
                    seen.content.push_str(t);
                }
                if let Some(t) = delta.get("reasoning_content").and_then(Value::as_str) {
                    seen.reasoning.push_str(t);
                }
                for tc in delta
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(args) = tc["function"]["arguments"].as_str() {
                        seen.arguments.push(args.to_string());
                    }
                }
            }
        }
        seen
    }

    fn assert_no_tags(text: &str) {
        for tag in CONTROL_TAGS {
            assert!(
                !text.contains(&format!("<|{tag}|>")),
                "leaked <|{tag}|> in {text:?}"
            );
        }
        assert!(!text.contains("<|"), "residual tag opener in {text:?}");
    }

    #[test]
    fn clean_stream_is_byte_identical() {
        for fixture in [CLEAN_TEXT, CLEAN_TOOL] {
            for chunk in [1, 3, 7, 4096] {
                let (out, s) = run(fixture, chunk);
                assert_eq!(out, fixture, "clean stream changed with chunk size {chunk}");
                assert_eq!(s.stripped(), 0);
            }
        }
    }

    #[test]
    fn leak_fixture_really_leaks() {
        // guards the fixture: this is the bug being fixed, not a strawman
        let seen = collect(LEAK);
        assert!(seen.content.contains("<|content_thinking|>"));
        assert!(seen.content.contains("<|end_message|>"));
        assert!(seen.reasoning.contains("<|content_model_end_sampling|>"));
    }

    #[test]
    fn leak_fixture_is_cleaned() {
        let (out, s) = run(LEAK, 4096);
        let seen = collect(&out);
        assert_no_tags(&seen.content);
        assert_no_tags(&seen.reasoning);
        assert_eq!(seen.content, "Hello worldThe answer is 4.");
        assert_eq!(seen.reasoning, "thinking");
        assert_eq!(s.stripped(), 5);
        assert!(seen.done, "[DONE] must survive");
    }

    #[test]
    fn tool_arguments_are_never_touched() {
        let (out, _) = run(LEAK, 4096);
        let seen = collect(&out);
        assert_eq!(
            seen.arguments,
            vec![r#"{"city":"<|content_text|>Paris"}"#.to_string()]
        );
    }

    #[test]
    fn framing_survives_every_chunk_boundary() {
        let baseline = run(LEAK, 4096).0;
        let base = collect(&baseline);
        for chunk in [1, 2, 5, 13, 64, 1024] {
            let (out, _) = run(LEAK, chunk);
            let seen = collect(&out);
            assert_eq!(
                seen.content, base.content,
                "content differs at chunk size {chunk}"
            );
            assert_eq!(seen.reasoning, base.reasoning);
            assert_eq!(seen.arguments, base.arguments);
            assert!(seen.done);
            assert!(
                out.ends_with("data: [DONE]\n\n"),
                "framing lost at chunk size {chunk}"
            );
        }
    }

    #[test]
    fn truncated_tag_is_flushed_not_dropped() {
        let (out, s) = run(TRUNCATED, 4096);
        let seen = collect(&out);
        // "<|end_mes" is not a complete tag: it must come out verbatim rather than vanish
        assert!(seen.content.ends_with("<|end_mes"), "{:?}", seen.content);
        assert!(seen.content.starts_with("partial answer "));
        assert_eq!(s.stripped(), 0);
        assert!(seen.done);
    }

    #[test]
    fn usage_chunk_and_finish_reason_are_preserved() {
        let (out, _) = run(LEAK, 4096);
        let seen = collect(&out);
        assert_eq!(seen.usage_chunks, 1);
        assert!(seen.finish.iter().any(|f| f == "stop"));
    }

    #[test]
    fn unknown_tags_are_kept() {
        let mut s = TagStripper::new();
        let out = s.feed("code <|not_a_tag|> stays");
        assert_eq!(out, "code <|not_a_tag|> stays");
        assert_eq!(s.stripped(), 0);
    }

    #[test]
    fn split_across_chunks_is_joined_then_stripped() {
        let mut s = TagStripper::new();
        assert_eq!(s.feed("hello <|content_th"), "hello ");
        assert_eq!(s.feed("inking|>world"), "world");
        assert_eq!(s.stripped(), 1);
    }

    #[test]
    fn incomplete_known_prefix_at_eof_is_flushed() {
        let mut s = TagStripper::new();
        assert_eq!(s.feed("text <|end_mes"), "text ");
        assert_eq!(s.take_pending(), "<|end_mes");
    }

    #[test]
    fn one_shot_strip_works() {
        let (out, n) = strip_tags("<|content_thinking|>a<|message_model|>b");
        assert_eq!(out, "ab");
        assert_eq!(n, 2);
    }
}
