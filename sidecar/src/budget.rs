//! Thinking budget (HANDOVER-SIDECAR.md §3A item 3).
//!
//! Inkling's thinking is unbounded: a prompt that sends it into a long analysis burns the whole
//! completion budget and the client gets an empty or truncated answer. The engine has no cap, so the
//! sidecar owns it: count `reasoning_content` per request, and when the level's cap is exceeded,
//! cancel the upstream stream, retry once at the next lower effort with a short nudge, then give up
//! with a clear error. Also reserve part of `max_tokens` for the answer.
//!
//! Caps (copy of Strata's): none/minimal 1,024 · low 2,048 · medium 4,096 · high 8,192 · xhigh/max
//! 16,384. Default level is high.
//!
//! This module is pure bookkeeping: no network, no streaming, no timers. `main.rs` owns the stream
//! and uses [`Plan`] to fix the request's `max_tokens` and [`ThinkingGuard`] to watch the reasoning
//! text as it arrives, cancelling and retrying with the numbers reported here.
//!
//! # Required public API (keep names; `main.rs` will be wired to them)
//!
//! - [`Effort::parse`], [`Effort::cap`], [`Effort::lower`], [`Effort::as_str`]
//! - [`Plan::from_request`] — reads `reasoning_effort` and `max_tokens`
//! - [`Plan::apply`] — raises a too-small `max_tokens` so the answer keeps its reserve
//! - [`Plan::effective_cap`] — the thinking cap that actually fits the request
//! - [`ThinkingGuard::new`], [`ThinkingGuard::add`], [`ThinkingGuard::seen`]

use serde_json::Value;
use std::fmt;

/// How hard the engine is allowed to think before the sidecar cuts it off.
///
/// `PartialOrd`/`Ord` order by intensity (Minimal is the least), matching [`Effort::lower`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Effort {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
}

impl Effort {
    /// Parse an effort string. Case-insensitive, trims whitespace.
    ///
    /// - `"none"` or `"minimal"` → [`Effort::Minimal`]
    /// - `"low"`, `"medium"`, `"high"` map to their namesakes
    /// - `"xhigh"`, `"x-high"` or `"max"` → [`Effort::XHigh`]
    /// - anything else (including `None` and the empty string) → [`Effort::High`]
    pub fn parse(s: Option<&str>) -> Effort {
        let s = s.map(str::trim).unwrap_or("").to_ascii_lowercase();
        match s.as_str() {
            "none" | "minimal" => Effort::Minimal,
            "low" => Effort::Low,
            "medium" => Effort::Medium,
            "high" => Effort::High,
            "xhigh" | "x-high" | "max" => Effort::XHigh,
            _ => Effort::High,
        }
    }

    /// The reasoning-token ceiling for this level.
    pub fn cap(self) -> u64 {
        match self {
            Effort::Minimal => 1_024,
            Effort::Low => 2_048,
            Effort::Medium => 4_096,
            Effort::High => 8_192,
            Effort::XHigh => 16_384,
        }
    }

    /// The next lower level, or `None` at [`Effort::Minimal`].
    pub fn lower(self) -> Option<Effort> {
        match self {
            Effort::Minimal => None,
            Effort::Low => Some(Effort::Minimal),
            Effort::Medium => Some(Effort::Low),
            Effort::High => Some(Effort::Medium),
            Effort::XHigh => Some(Effort::High),
        }
    }

    /// The canonical wire spelling (also used by [`Effort::parse`]).
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Budget bookkeeping for one request: the requested effort and `max_tokens`, and the derived caps.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    effort: Effort,
    max_tokens: Option<u64>,
}

impl Plan {
    /// Read `reasoning_effort` (a string) and `max_tokens` (a non-negative integer) from the body.
    pub fn from_request(body: &Value) -> Plan {
        let effort = Effort::parse(body.get("reasoning_effort").and_then(Value::as_str));
        let max_tokens = body.get("max_tokens").and_then(Value::as_u64);
        Plan { effort, max_tokens }
    }

    /// The effort level requested (defaulting to [`Effort::High`]).
    pub fn effort(&self) -> Effort {
        self.effort
    }

    /// The cap for the requested effort level, independent of `max_tokens`.
    pub fn level_cap(&self) -> u64 {
        self.effort.cap()
    }

    /// How much of `max_tokens` to keep for the answer: `min(max(512, max_tokens/4), max_tokens/2)`.
    /// `0` when `max_tokens` is absent.
    pub fn answer_reserve(&self) -> u64 {
        match self.max_tokens {
            None => 0,
            Some(mt) => 512u64.max(mt / 4).min(mt / 2),
        }
    }

    /// The thinking cap that actually fits this request: `min(level_cap, max_tokens - reserve)`,
    /// floored at 256 so a cap never collapses to zero.
    pub fn effective_cap(&self) -> u64 {
        let raw = match self.max_tokens {
            Some(mt) => self
                .level_cap()
                .min(mt.saturating_sub(self.answer_reserve())),
            None => self.level_cap(),
        };
        raw.max(256)
    }

    /// Raise a too-small `max_tokens` to `effective_cap + reserve` so the answer keeps its reserve.
    ///
    /// Never shrinks the client's value and never writes the key when it is absent; when nothing
    /// needs changing (the normal case) this returns `None`. `Some(n)` is the value written.
    pub fn apply(&self, body: &mut Value) -> Option<u64> {
        let mt = body.get("max_tokens").and_then(Value::as_u64)?;
        let target = self.effective_cap() + self.answer_reserve();
        if target > mt {
            if let Some(slot) = body.get_mut("max_tokens") {
                *slot = Value::from(target);
                return Some(target);
            }
        }
        None
    }
}

/// Counts reasoning tokens as they stream in and reports the first crossing of a cap.
///
/// One "token" is estimated as `ceil(chars / 4)`: it is an approximation (never a tokenizer), so it
/// counts UTF-8 characters — never bytes — and rounds up so a 1-char delta still registers.
#[derive(Clone, Copy, Debug)]
pub struct ThinkingGuard {
    cap: u64,
    seen: u64,
    exceeded: bool,
}

impl ThinkingGuard {
    pub fn new(cap: u64) -> Self {
        ThinkingGuard {
            cap,
            seen: 0,
            exceeded: false,
        }
    }

    /// Add a piece of reasoning text. Returns `true` exactly once, on the call that first pushes the
    /// accumulated estimate past `cap`; `false` before and after.
    pub fn add(&mut self, text: &str) -> bool {
        self.seen = self.seen.saturating_add(token_estimate(text));
        if self.exceeded {
            false
        } else if self.seen > self.cap {
            self.exceeded = true;
            true
        } else {
            false
        }
    }

    /// The accumulated token estimate so far.
    pub fn seen(&self) -> u64 {
        self.seen
    }
}

/// Estimate the token count of a text: `ceil(chars / 4)`, counting UTF-8 characters, not bytes.
fn token_estimate(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_every_effort_string() {
        assert_eq!(Effort::parse(Some("none")), Effort::Minimal);
        assert_eq!(Effort::parse(Some("minimal")), Effort::Minimal);
        assert_eq!(Effort::parse(Some("low")), Effort::Low);
        assert_eq!(Effort::parse(Some("medium")), Effort::Medium);
        assert_eq!(Effort::parse(Some("high")), Effort::High);
        assert_eq!(Effort::parse(Some("xhigh")), Effort::XHigh);
        assert_eq!(Effort::parse(Some("x-high")), Effort::XHigh);
        assert_eq!(Effort::parse(Some("max")), Effort::XHigh);
    }

    #[test]
    fn parse_is_case_insensitive_and_trims() {
        assert_eq!(Effort::parse(Some("HIGH")), Effort::High);
        assert_eq!(Effort::parse(Some("  XHigh  ")), Effort::XHigh);
        assert_eq!(Effort::parse(Some("\tlow\n")), Effort::Low);
        assert_eq!(Effort::parse(Some("Max")), Effort::XHigh);
    }

    #[test]
    fn parse_unknown_and_none_default_to_high() {
        assert_eq!(Effort::parse(None), Effort::High);
        assert_eq!(Effort::parse(Some("")), Effort::High);
        assert_eq!(Effort::parse(Some("banana")), Effort::High);
        assert_eq!(Effort::parse(Some("  ")), Effort::High);
    }

    #[test]
    fn caps_match_strata() {
        assert_eq!(Effort::Minimal.cap(), 1_024);
        assert_eq!(Effort::Low.cap(), 2_048);
        assert_eq!(Effort::Medium.cap(), 4_096);
        assert_eq!(Effort::High.cap(), 8_192);
        assert_eq!(Effort::XHigh.cap(), 16_384);
    }

    #[test]
    fn lower_chain_reaches_none() {
        let mut level = Effort::XHigh;
        let mut seen = vec![];
        while let Some(next) = level.lower() {
            seen.push(next);
            level = next;
        }
        assert_eq!(
            seen,
            vec![Effort::High, Effort::Medium, Effort::Low, Effort::Minimal]
        );
        assert_eq!(level, Effort::Minimal);
        assert_eq!(level.lower(), None);
    }

    #[test]
    fn as_str_round_trips_through_parse() {
        for effort in [
            Effort::Minimal,
            Effort::Low,
            Effort::Medium,
            Effort::High,
            Effort::XHigh,
        ] {
            assert_eq!(Effort::parse(Some(effort.as_str())), effort);
        }
        assert_eq!(Effort::XHigh.to_string(), "xhigh");
        assert_eq!(format!("{}", Effort::Low), "low");
    }

    fn plan(body: Value) -> Plan {
        Plan::from_request(&body)
    }

    #[test]
    fn claude_code_31999_at_high() {
        let p = plan(serde_json::json!({ "reasoning_effort": "high", "max_tokens": 31999 }));
        assert_eq!(p.effort(), Effort::High);
        assert_eq!(p.level_cap(), 8_192);
        assert_eq!(p.answer_reserve(), 7_999);
        assert_eq!(p.effective_cap(), 8_192);
    }

    #[test]
    fn max_tokens_1000_halves() {
        let p = plan(serde_json::json!({ "max_tokens": 1000 }));
        assert_eq!(p.effort(), Effort::High); // default
        assert_eq!(p.answer_reserve(), 500);
        assert_eq!(p.effective_cap(), 500);
    }

    #[test]
    fn tiny_max_tokens_floors_at_256() {
        let p = plan(serde_json::json!({ "max_tokens": 64 }));
        assert_eq!(p.answer_reserve(), 32);
        assert_eq!(p.effective_cap(), 256);
    }

    #[test]
    fn absent_max_tokens_has_no_reserve() {
        let p = plan(serde_json::json!({ "reasoning_effort": "medium" }));
        assert_eq!(p.effort(), Effort::Medium);
        assert_eq!(p.level_cap(), 4_096);
        assert_eq!(p.answer_reserve(), 0);
        assert_eq!(p.effective_cap(), 4_096);

        // apply must leave a body with no `max_tokens` key alone.
        let mut body = serde_json::json!({ "reasoning_effort": "medium" });
        assert_eq!(p.apply(&mut body), None);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn apply_never_lowers_a_value() {
        for mt in [31999u64, 10_000, 5_000, 2_000, 1_000] {
            let mut body = serde_json::json!({ "max_tokens": mt });
            let p = Plan::from_request(&body);
            let before = body["max_tokens"].as_u64().unwrap();
            assert_eq!(p.apply(&mut body), None, "apply touched max_tokens={mt}");
            assert_eq!(body["max_tokens"].as_u64().unwrap(), before);
        }
    }

    #[test]
    fn apply_raises_a_too_small_value() {
        let mut body = serde_json::json!({ "max_tokens": 64 });
        let p = Plan::from_request(&body);
        // reserve 32, floored effective cap 256 => target 288
        assert_eq!(p.apply(&mut body), Some(288));
        assert_eq!(body["max_tokens"].as_u64().unwrap(), 288);
    }

    #[test]
    fn guard_crosses_exactly_at_boundary_then_one_over() {
        let mut g = ThinkingGuard::new(100);
        // 400 chars == 100 tokens: at the boundary, not past it.
        assert!(!g.add(&"x".repeat(400)));
        assert_eq!(g.seen(), 100);
        // one more char crosses it.
        assert!(g.add("y"));
        assert_eq!(g.seen(), 101);
    }

    #[test]
    fn guard_fires_only_on_first_crossing() {
        let mut g = ThinkingGuard::new(4);
        assert!(!g.add("aaaa")); // 4 chars == 1 token
        assert!(!g.add(&"b".repeat(12))); // 12 chars == 3 tokens => total 4, still not over
        assert!(g.add("c")); // total 5 tokens => first crossing
        assert!(!g.add("dddd")); // already exceeded: stays false
        assert_eq!(g.seen(), 6);
    }

    #[test]
    fn guard_counts_multibyte_utf8_chars_not_bytes() {
        let mut g = ThinkingGuard::new(1);
        // '🦀' is 4 bytes but 1 char; four of them == 4 chars == 1 token.
        assert!(!g.add("🦀🦀🦀🦀"));
        assert_eq!(g.seen(), 1);
        assert!(g.add("🦀")); // 5 chars == ceil(5/4) == 2 tokens, crosses 1
        assert_eq!(g.seen(), 2);
    }

    #[test]
    fn guard_empty_string_adds_nothing() {
        let mut g = ThinkingGuard::new(0);
        assert!(!g.add(""));
        assert_eq!(g.seen(), 0);
    }

    #[test]
    fn token_estimate_rounds_up() {
        assert_eq!(token_estimate(""), 0);
        assert_eq!(token_estimate("abcd"), 1);
        assert_eq!(token_estimate("abcde"), 2);
        assert_eq!(token_estimate("abcdefgh"), 2);
        assert_eq!(token_estimate("abcdefghi"), 3);
    }
}
