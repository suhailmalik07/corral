//! Poll orchestration: turn the sidecar's three HTTP endpoints into one
//! [`Snapshot`] per poll.
//!
//! The collector is deliberately **synchronous and one-shot** (`poll()`). It owns
//! no background thread and no global state — scheduling (a 500 ms timer, a GPUI
//! task, or a phase-2 control panel pausing/resuming polls) is entirely up to the
//! caller. This keeps the data layer usable from any UI without rework: a panel
//! can stop calling `poll()` while a model loads and resume afterwards.

use std::time::{Instant, SystemTime};

use super::demo::Demo;
use super::history::History;
use super::http::{parse_model_id, Client};
use super::prometheus::parse as parse_metrics;
use super::rate::{RateTracker, Rates};
use super::requests::{p50_ms, parse_json};
use super::snapshot::{Snapshot, Totals};
use super::SPARKLINE_CAPACITY;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Live,
    Demo,
}

pub struct Collector {
    client: Option<Client>,
    demo: Option<Demo>,
    base_url: String,
    history: History,
    tracker: RateTracker,
    connected_since: Option<Instant>,
    poll_count: u64,
}

impl Collector {
    pub fn live(base_url: &str) -> Self {
        Collector {
            client: Some(Client::new(base_url)),
            demo: None,
            base_url: base_url.trim_end_matches('/').to_string(),
            history: History::new(SPARKLINE_CAPACITY),
            tracker: RateTracker::new(),
            connected_since: None,
            poll_count: 0,
        }
    }

    pub fn demo(base_url: &str) -> Self {
        Collector {
            client: None,
            demo: Some(Demo::new(base_url)),
            base_url: base_url.trim_end_matches('/').to_string(),
            history: History::new(SPARKLINE_CAPACITY),
            tracker: RateTracker::new(),
            connected_since: None,
            poll_count: 0,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn is_demo(&self) -> bool {
        self.demo.is_some()
    }

    pub fn mode(&self) -> Mode {
        if self.is_demo() {
            Mode::Demo
        } else {
            Mode::Live
        }
    }

    /// Perform one poll and return the resulting [`Snapshot`]. Never panics;
    /// a dead sidecar yields a disconnected snapshot with `error` set.
    pub fn poll(&mut self) -> Snapshot {
        self.poll_count += 1;
        match self.demo.as_mut() {
            Some(d) => d.next(self.poll_count),
            None => self.poll_live(),
        }
    }

    fn poll_live(&mut self) -> Snapshot {
        let client = self.client.as_ref().expect("live collector has a client");

        // Liveness is the `/v1/models` call; it also yields the loaded model id.
        let (model_id, conn_err) = match client.get_models() {
            Ok(body) => (parse_model_id(&body), None),
            Err(e) => (None, Some(e)),
        };

        if let Some(e) = conn_err {
            return Snapshot {
                base_url: self.base_url.clone(),
                demo: false,
                connected: false,
                error: Some(format!("sidecar not running on {}: {e}", self.base_url)),
                model_id: None,
                totals: Totals::default(),
                rates: Rates::default(),
                requests: Vec::new(),
                ttft_p50_ms: None,
                ttft_last_ms: None,
                sparkline: self.history.as_vec(),
                uptime_secs: 0,
                poll_count: self.poll_count,
                fetched_at: SystemTime::now(),
            };
        }

        // Metrics drive the cards; a partial/failed read degrades to zeros.
        let totals = match client.get_metrics() {
            Ok(body) => Totals::from_metrics(&parse_metrics(&body)),
            Err(_) => Totals::default(),
        };

        // The request ring is non-fatal: an empty table beats a dead dashboard.
        let requests = client
            .get_requests(50)
            .ok()
            .and_then(|body| parse_json(&body).ok())
            .unwrap_or_default();

        // Instantaneous rates from cumulative counters.
        let rates = self
            .tracker
            .update(totals.requests as f64, totals.completion_tokens as f64);

        // Sparkline sample = instantaneous completion tok/s, falling back to the
        // cumulative decode mean on the first poll (no delta yet).
        let sample = rates
            .completion_tps
            .or(totals.decode_tps_mean)
            .unwrap_or(0.0);
        self.history.push(sample);

        if self.connected_since.is_none() {
            self.connected_since = Some(Instant::now());
        }
        let uptime_secs = self
            .connected_since
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);

        Snapshot {
            base_url: self.base_url.clone(),
            demo: false,
            connected: true,
            error: None,
            model_id,
            totals,
            rates,
            ttft_p50_ms: p50_ms(&requests),
            ttft_last_ms: requests.first().map(|r| r.ttft_ms),
            requests,
            sparkline: self.history.as_vec(),
            uptime_secs,
            poll_count: self.poll_count,
            fetched_at: SystemTime::now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_collector_returns_demo_snapshots() {
        let mut c = Collector::demo("http://127.0.0.1:8090");
        let s = c.poll();
        assert!(s.demo);
        assert!(s.connected);
        assert_eq!(c.mode(), Mode::Demo);
        assert!(c.is_demo());
    }

    #[test]
    fn live_collector_reports_connection_failure() {
        // Nothing listens here; this must come back as a disconnected snapshot,
        // never a panic.
        let mut c = Collector::live("http://127.0.0.1:9");
        let s = c.poll();
        assert!(!s.connected);
        assert!(s.error.is_some());
        assert!(s.model_id.is_none());
        assert_eq!(s.requests.len(), 0);
        assert_eq!(c.mode(), Mode::Live);
        assert!(!c.is_demo());
    }

    #[test]
    fn base_url_is_trimmed() {
        let c = Collector::live("http://127.0.0.1:8090/");
        assert_eq!(c.base_url(), "http://127.0.0.1:8090");
    }
}
