//! `--demo` mode: synthesize a plausible, evolving [`Snapshot`] with no engine.
//!
//! The simulator drives an in-flight generation that emits a random token count
//! each step (~500 ms), finalizes it into the recent-request ring after a random
//! number of steps, and keeps cumulative counters and summary sums consistent so
//! the same [`Snapshot`] the UI renders is produced with realistic values.

use std::collections::VecDeque;
use std::time::Instant;

use super::history::History;
use super::rate::Rates;
use super::requests::{p50_ms, RequestRecord};
use super::snapshot::{Snapshot, Totals};
use super::SPARKLINE_CAPACITY;

/// Simulated step length in seconds (matches the default 500 ms poll interval).
const STEP_SECS: f64 = 0.5;
/// Recent-request ring size (matches `GET /requests?limit=50`).
const RECENT_CAP: usize = 50;
/// Sliding window (in steps) for the requests/min rate.
const RATE_WINDOW_STEPS: usize = 120;

const CLIENTS: [&str; 3] = ["opencode", "claude", "curl"];
const PATHS: [&str; 3] = ["/v1/chat/completions", "/v1/messages", "/v1/completions"];

struct InFlight {
    id: String,
    client: String,
    path: String,
    stream: bool,
    prompt_tokens: u64,
    completion_tokens: u64,
    reasoning_tokens: u64,
    ttft_ms: f64,
    steps: u64,
    target_steps: u64,
    status: String,
    started_at_ms: u64,
}

pub struct Demo {
    base_url: String,
    model_id: String,
    started: Instant,
    rng: u64,
    seq: u64,

    // Cumulative counters (mirror the sidecar metrics).
    requests_total: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    reasoning_tokens: u64,
    stripped: u64,
    retries: u64,
    // Summary accumulators.
    ttft_sum: f64,
    ttft_count: u64,
    decode_sum: f64,
    decode_count: u64,
    ms_sum: f64,
    ms_count: u64,

    recent: VecDeque<RequestRecord>,
    history: History,
    // Rolling window of finalizations (1 per step) for requests/min.
    finalization_window: VecDeque<u64>,

    in_flight: Option<InFlight>,
}

impl Demo {
    pub fn new(base_url: &str) -> Self {
        Demo {
            base_url: base_url.trim_end_matches('/').to_string(),
            model_id: "Qwen2.5-7B-Instruct".to_string(),
            started: Instant::now(),
            // Fixed seed → deterministic sequence.
            rng: 0x9E3779B97F4A7C15,
            seq: 0,
            requests_total: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            reasoning_tokens: 0,
            stripped: 0,
            retries: 0,
            ttft_sum: 0.0,
            ttft_count: 0,
            decode_sum: 0.0,
            decode_count: 0,
            ms_sum: 0.0,
            ms_count: 0,
            recent: VecDeque::with_capacity(RECENT_CAP),
            history: History::new(SPARKLINE_CAPACITY),
            finalization_window: VecDeque::with_capacity(RATE_WINDOW_STEPS),
            in_flight: None,
        }
    }

    pub fn next(&mut self, poll_count: u64) -> Snapshot {
        // 1. Close the in-flight request once its token budget is spent, then
        //    open a fresh one.
        let finalized = self
            .in_flight
            .as_ref()
            .map(|f| f.steps >= f.target_steps)
            .unwrap_or(false);
        if finalized {
            if let Some(f) = self.in_flight.take() {
                self.finalize(f);
            }
        }
        if self.in_flight.is_none() {
            self.start_request();
        }

        // 2. Advance the in-flight generation by a random token burst.
        let tok_added = self.burst();
        if let Some(f) = self.in_flight.as_mut() {
            f.completion_tokens += tok_added;
            f.steps += 1;
        }
        self.completion_tokens += tok_added;

        let instant_tps = tok_added as f64 / STEP_SECS;

        // 3. Rolling requests/min: count finalizations per step.
        self.finalization_window
            .push_back(if finalized { 1 } else { 0 });
        if self.finalization_window.len() > RATE_WINDOW_STEPS {
            self.finalization_window.pop_front();
        }

        // 4. Assemble the snapshot from current state.
        let recent: Vec<RequestRecord> = self.recent.iter().cloned().collect();
        let requests_per_min = if self.finalization_window.is_empty() {
            None
        } else {
            let n: u64 = self.finalization_window.iter().sum();
            let secs = self.finalization_window.len() as f64 * STEP_SECS;
            Some(n as f64 / secs * 60.0)
        };

        self.history.push(instant_tps);

        Snapshot {
            base_url: self.base_url.clone(),
            demo: true,
            connected: true,
            error: None,
            model_id: Some(self.model_id.clone()),
            totals: self.totals(),
            rates: Rates {
                requests_per_min,
                completion_tps: Some(instant_tps),
            },
            ttft_p50_ms: p50_ms(&recent),
            ttft_last_ms: recent.first().map(|r| r.ttft_ms),
            requests: recent,
            sparkline: self.history.as_vec(),
            uptime_secs: self.started.elapsed().as_secs(),
            poll_count,
            fetched_at: std::time::SystemTime::now(),
        }
    }

    fn totals(&self) -> Totals {
        Totals {
            requests: self.requests_total,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            reasoning_tokens: self.reasoning_tokens,
            stripped_tags: self.stripped,
            retries: self.retries,
            ttft_mean_ms: mean(self.ttft_sum, self.ttft_count),
            decode_tps_mean: mean(self.decode_sum, self.decode_count),
            request_ms_mean: mean(self.ms_sum, self.ms_count),
        }
    }

    fn start_request(&mut self) {
        self.seq += 1;
        let prompt = self.range(100, 2048);
        let reasoning = if self.rand() < 0.5 {
            self.range(0, 400)
        } else {
            0
        };
        let status = match self.rand() {
            r if r < 0.88 => "200".to_string(),
            r if r < 0.95 => "429".to_string(),
            r if r < 0.985 => "500".to_string(),
            _ => "err".to_string(),
        };
        self.in_flight = Some(InFlight {
            id: format!("ie-demo-{:08x}", self.seq),
            client: CLIENTS[(self.rand() * CLIENTS.len() as f64) as usize].to_string(),
            path: PATHS[(self.rand() * PATHS.len() as f64) as usize].to_string(),
            stream: self.rand() < 0.8,
            prompt_tokens: prompt,
            completion_tokens: 0,
            reasoning_tokens: reasoning,
            ttft_ms: self.range(40, 700) as f64,
            steps: 0,
            target_steps: self.range(2, 12),
            status,
            started_at_ms: now_ms(),
        });
    }

    fn finalize(&mut self, f: InFlight) {
        let decode_tps = if f.steps > 0 {
            f.completion_tokens as f64 / (f.steps as f64 * STEP_SECS)
        } else {
            0.0
        };
        let ms = f.ttft_ms
            + f.completion_tokens as f64 / decode_tps.max(1.0) * 1000.0
            + self.range(0, 200) as f64;
        let retries = self.range(0, 2);
        let stripped = self.range(0, 3);

        self.requests_total += 1;
        self.prompt_tokens += f.prompt_tokens;
        self.reasoning_tokens += f.reasoning_tokens;
        self.retries += retries;
        self.stripped += stripped;
        self.ttft_sum += f.ttft_ms;
        self.ttft_count += 1;
        self.decode_sum += decode_tps;
        self.decode_count += 1;
        self.ms_sum += ms;
        self.ms_count += 1;

        self.recent.push_front(RequestRecord {
            id: f.id,
            client: f.client,
            model: self.model_id.clone(),
            path: f.path,
            stream: f.stream,
            status: f.status,
            ms,
            ttft_ms: f.ttft_ms,
            decode_tps,
            prompt_tokens: f.prompt_tokens,
            completion_tokens: f.completion_tokens,
            reasoning_tokens: f.reasoning_tokens,
            retries,
            stripped,
            at_ms: f.started_at_ms,
        });
        if self.recent.len() > RECENT_CAP {
            self.recent.pop_back();
        }
    }

    /// A random token burst: idle ~15% of the time, otherwise 0..=90 tokens.
    fn burst(&mut self) -> u64 {
        if self.rand() < 0.15 {
            0
        } else {
            self.range(1, 90)
        }
    }

    /// xorshift64* → `f64` in `[0, 1)`.
    fn rand(&mut self) -> f64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        let y = (x >> 11) as f64;
        y / ((1u64 << 53) as f64)
    }

    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + ((self.rand() * (hi - lo + 1) as f64) as u64)
    }
}

fn mean(sum: f64, count: u64) -> Option<f64> {
    if count > 0 {
        Some(sum / count as f64)
    } else {
        None
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn produces_connected_snapshots() {
        let mut d = Demo::new("http://127.0.0.1:8090");
        let snap = d.next(1);
        assert!(snap.demo);
        assert!(snap.connected);
        assert_eq!(snap.base_url, "http://127.0.0.1:8090");
        assert_eq!(snap.model_id.as_deref(), Some("Qwen2.5-7B-Instruct"));
        assert_eq!(snap.poll_count, 1);
        assert!(snap.error.is_none());
    }

    #[test]
    fn accumulates_totals_and_requests_over_time() {
        let mut d = Demo::new("http://127.0.0.1:8090");
        let mut last = d.next(1);
        for i in 2..=200 {
            last = d.next(i);
        }
        // After many steps at least one request has finalized.
        assert!(last.totals.requests > 0);
        assert!(last.totals.completion_tokens > 0);
        assert!(!last.requests.is_empty());
        // Sparkline has filled up to its capacity.
        assert!(last.sparkline.len() <= SPARKLINE_CAPACITY);
        assert!(!last.sparkline.is_empty());
    }

    #[test]
    fn deterministic_given_seed() {
        let mut a = Demo::new("http://x");
        let mut b = Demo::new("http://x");
        for i in 1..=30 {
            let sa = a.next(i);
            let sb = b.next(i);
            assert_eq!(sa.totals, sb.totals);
            assert_eq!(sa.requests, sb.requests);
        }
    }
}
