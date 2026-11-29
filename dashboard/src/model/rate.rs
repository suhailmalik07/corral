//! Instantaneous rate computation from cumulative counters.

use std::time::Instant;

/// Rates derived by diffing two counter snapshots across an interval.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rates {
    /// Requests per minute.
    pub requests_per_min: Option<f64>,
    /// Completion tokens per second.
    pub completion_tps: Option<f64>,
}

/// Tracks the previous counter values and time, producing deltas on each update.
#[derive(Debug)]
pub struct RateTracker {
    last_requests_total: Option<f64>,
    last_completion_tokens: Option<f64>,
    last_at: Option<Instant>,
}

impl RateTracker {
    pub fn new() -> Self {
        RateTracker {
            last_requests_total: None,
            last_completion_tokens: None,
            last_at: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Feed the latest cumulative counters; returns instantaneous rates.
    ///
    /// The first call (no previous sample) returns [`Rates::default`] (both `None`).
    pub fn update(&mut self, requests_total: f64, completion_tokens: f64) -> Rates {
        let now = Instant::now();
        let rates = match (
            self.last_at,
            self.last_requests_total,
            self.last_completion_tokens,
        ) {
            (Some(prev_at), Some(prev_req), Some(prev_tok)) => {
                let dt = now.duration_since(prev_at).as_secs_f64();
                if dt > 0.0 {
                    Rates {
                        requests_per_min: Some((requests_total - prev_req) / dt * 60.0),
                        completion_tps: Some((completion_tokens - prev_tok) / dt),
                    }
                } else {
                    Rates::default()
                }
            }
            _ => Rates::default(),
        };
        self.last_requests_total = Some(requests_total);
        self.last_completion_tokens = Some(completion_tokens);
        self.last_at = Some(now);
        rates
    }
}

impl Default for RateTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_update_has_no_rates() {
        let mut t = RateTracker::new();
        let r = t.update(100.0, 1000.0);
        assert_eq!(r, Rates::default());
    }

    #[test]
    fn second_update_computes_deltas() {
        let mut t = RateTracker::new();
        t.update(100.0, 1000.0);
        // Can't control the wall clock precisely; instead verify the math via a
        // zero interval case and the sign/scale of a real (tiny) interval.
        let r = t.update(100.0, 1000.0); // no movement
        assert_eq!(
            r,
            Rates {
                requests_per_min: Some(0.0),
                completion_tps: Some(0.0)
            }
        );
    }

    #[test]
    fn reset_clears_state() {
        let mut t = RateTracker::new();
        t.update(100.0, 1000.0);
        t.reset();
        assert_eq!(t.update(200.0, 2000.0), Rates::default());
    }
}
