//! The [`Snapshot`] the renderer displays, and the [`Totals`] it aggregates.

use std::time::SystemTime;

use super::prometheus::Metrics;
use super::rate::Rates;
use super::requests::RequestRecord;

/// Cumulative counters and summary means read straight from `/metrics`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub stripped_tags: u64,
    pub retries: u64,
    pub ttft_mean_ms: Option<f64>,
    pub decode_tps_mean: Option<f64>,
    pub request_ms_mean: Option<f64>,
}

impl Totals {
    /// Derive totals from parsed Prometheus metrics.
    ///
    /// Counters default to 0 and summary means to `None` when the metric is
    /// absent, so the dashboard degrades gracefully while the observability
    /// module is still being written.
    pub fn from_metrics(m: &Metrics) -> Totals {
        Totals {
            requests: m.sum("ie_sidecar_requests_total") as u64,
            prompt_tokens: m.sum("ie_sidecar_prompt_tokens_total") as u64,
            completion_tokens: m.sum("ie_sidecar_completion_tokens_total") as u64,
            reasoning_tokens: m.sum("ie_sidecar_reasoning_tokens_total") as u64,
            stripped_tags: m.sum("ie_sidecar_stripped_tags_total") as u64,
            retries: m.sum("ie_sidecar_retries_total") as u64,
            ttft_mean_ms: mean(m, "ie_sidecar_ttft_ms"),
            decode_tps_mean: mean(m, "ie_sidecar_decode_tps"),
            request_ms_mean: mean(m, "ie_sidecar_request_ms"),
        }
    }
}

fn mean(m: &Metrics, base: &str) -> Option<f64> {
    let (sum, count) = m.sum_count(base)?;
    if count > 0.0 {
        Some(sum / count)
    } else {
        None
    }
}

/// One poll's worth of everything the UI renders.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub base_url: String,
    pub demo: bool,
    /// `false` means the sidecar could not be reached; `error` describes why.
    pub connected: bool,
    pub error: Option<String>,
    pub model_id: Option<String>,
    pub totals: Totals,
    pub rates: Rates,
    /// Recent finished requests, newest first.
    pub requests: Vec<RequestRecord>,
    pub ttft_p50_ms: Option<f64>,
    pub ttft_last_ms: Option<f64>,
    /// `tok/s` samples, oldest → newest, for the sparkline.
    pub sparkline: Vec<f64>,
    /// Seconds since the dashboard first saw the sidecar (session uptime).
    pub uptime_secs: u64,
    pub poll_count: u64,
    /// Wall-clock time of this poll, for the footer.
    pub fetched_at: SystemTime,
}

impl Snapshot {
    /// Reasoning share of total output tokens, as a percentage.
    pub fn reasoning_share_pct(&self) -> Option<f64> {
        let denom = self.totals.completion_tokens + self.totals.reasoning_tokens;
        if denom == 0 {
            None
        } else {
            Some(self.totals.reasoning_tokens as f64 / denom as f64 * 100.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_from_metrics_default_to_zero() {
        let m = Metrics::default();
        let t = Totals::from_metrics(&m);
        assert_eq!(t.requests, 0);
        assert_eq!(t.ttft_mean_ms, None);
    }

    #[test]
    fn reasoning_share_handles_zero_denominator() {
        let snap = Snapshot {
            base_url: String::new(),
            demo: false,
            connected: true,
            error: None,
            model_id: None,
            totals: Totals::default(),
            rates: Rates::default(),
            requests: vec![],
            ttft_p50_ms: None,
            ttft_last_ms: None,
            sparkline: vec![],
            uptime_secs: 0,
            poll_count: 0,
            fetched_at: SystemTime::now(),
        };
        assert_eq!(snap.reasoning_share_pct(), None);
    }

    #[test]
    fn reasoning_share_percentage() {
        let snap = Snapshot {
            totals: Totals {
                completion_tokens: 300,
                reasoning_tokens: 100,
                ..Totals::default()
            },
            ..Snapshot {
                base_url: String::new(),
                demo: false,
                connected: true,
                error: None,
                model_id: None,
                totals: Totals::default(),
                rates: Rates::default(),
                requests: vec![],
                ttft_p50_ms: None,
                ttft_last_ms: None,
                sparkline: vec![],
                uptime_secs: 0,
                poll_count: 0,
                fetched_at: SystemTime::now(),
            }
        };
        assert_eq!(snap.reasoning_share_pct(), Some(25.0));
    }
}
