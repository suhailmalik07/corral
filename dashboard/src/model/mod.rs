//! Pure data layer. No GPUI, no UI, no platform code — only HTTP, parsing and
//! arithmetic, all unit-tested.

pub mod collector;
pub mod demo;
pub mod history;
pub mod http;
pub mod prometheus;
pub mod rate;
pub mod requests;
pub mod snapshot;

pub use collector::{Collector, Mode};
pub use history::History;
pub use prometheus::{parse as parse_prometheus, Metric, Metrics};
pub use rate::{RateTracker, Rates};
pub use requests::{p50_ms, parse_json as parse_requests, RequestRecord, StatusClass};
pub use snapshot::{Snapshot, Totals};

/// Number of `tok/s` samples kept in the history ring.
///
/// At the default 500 ms poll interval this is one minute of history. The UI is
/// expected to draw the most recent [`SPARKLINE_DRAW`] samples as the sparkline.
pub const SPARKLINE_CAPACITY: usize = 120;

/// Number of most-recent history samples the sparkline should draw.
pub const SPARKLINE_DRAW: usize = 60;
