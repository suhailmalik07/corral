//! Prometheus text exposition (version 0.0.4) parser.
//!
//! We only need the small subset the sidecar emits: `name{labels} value`,
//! optionally followed by a timestamp. `#` lines are comments and are ignored.

/// One parsed Prometheus sample.
#[derive(Debug, Clone, PartialEq)]
pub struct Metric {
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub value: f64,
    pub timestamp_ms: Option<i64>,
}

/// All samples parsed from a single exposition body.
#[derive(Debug, Clone, Default)]
pub struct Metrics {
    pub samples: Vec<Metric>,
}

impl Metrics {
    /// The first sample whose name matches `name` exactly.
    pub fn sample(&self, name: &str) -> Option<f64> {
        self.samples
            .iter()
            .find(|m| m.name == name)
            .map(|m| m.value)
    }

    /// Sum of every sample whose name matches `name`.
    ///
    /// Labeled counters (e.g. `ie_sidecar_requests_total{client,status}`) are
    /// aggregated by summing all label combinations.
    pub fn sum(&self, name: &str) -> f64 {
        self.samples
            .iter()
            .filter(|m| m.name == name)
            .map(|m| m.value)
            .sum()
    }

    /// Whether any sample with this name exists.
    pub fn has(&self, name: &str) -> bool {
        self.samples.iter().any(|m| m.name == name)
    }

    /// Value of the sample whose name and `(label == value)` pair both match.
    pub fn with_label(&self, name: &str, label: &str, value: &str) -> Option<f64> {
        self.samples
            .iter()
            .find(|m| m.name == name && m.labels.iter().any(|(k, v)| k == label && v == value))
            .map(|m| m.value)
    }

    /// `(sum, count)` of a `_sum`/`_count` summary pair, if both are present.
    pub fn sum_count(&self, base: &str) -> Option<(f64, f64)> {
        let s = self.sum(&format!("{base}_sum"));
        let c = self.sum(&format!("{base}_count"));
        if self.has(&format!("{base}_sum")) && self.has(&format!("{base}_count")) {
            Some((s, c))
        } else {
            None
        }
    }
}

/// Parse a Prometheus text body into [`Metrics`]. Malformed lines are skipped
/// (never an error — the endpoint is still being written in parallel).
pub fn parse(text: &str) -> Metrics {
    let mut samples = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(m) = parse_line(line) {
            samples.push(m);
        }
    }
    Metrics { samples }
}

fn parse_line(line: &str) -> Option<Metric> {
    let (name, mut rest) = take_name(line)?;
    let mut labels = Vec::new();
    if rest.starts_with('{') {
        let (parsed, tail) = take_labels(rest)?;
        labels = parsed;
        rest = tail;
    }
    let mut fields = rest.split_whitespace();
    let value = parse_float(fields.next()?)?;
    let timestamp_ms = fields.next().and_then(|t| t.parse::<i64>().ok());
    Some(Metric {
        name: name.to_string(),
        labels,
        value,
        timestamp_ms,
    })
}

/// Metric name is `[a-zA-Z_:][a-zA-Z0-9_:]*`; returns it and the remainder.
fn take_name(line: &str) -> Option<(&str, &str)> {
    let end = line
        .find(|c: char| c == '{' || c.is_whitespace())
        .unwrap_or(line.len());
    if end == 0 {
        return None;
    }
    Some((&line[..end], &line[end..]))
}

/// Parses a `{k="v", ...}` block, returning `(labels, rest)`.
fn take_labels(rest: &str) -> Option<(Vec<(String, String)>, &str)> {
    let close = rest.find('}')?;
    let inner = &rest[1..close];
    Some((parse_labels(inner), &rest[close + 1..]))
}

fn parse_labels(inner: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Skip commas/whitespace between pairs.
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let eq = match inner[i..].find('=') {
            Some(p) => i + p,
            None => break,
        };
        let key = inner[i..eq].trim().to_string();
        i = eq + 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            break;
        }
        i += 1; // opening quote
        let mut val = String::new();
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() => {
                    let n = bytes[i + 1];
                    match n {
                        b'n' => val.push('\n'),
                        b't' => val.push('\t'),
                        b'\\' => val.push('\\'),
                        b'"' => val.push('"'),
                        other => val.push(other as char),
                    }
                    i += 2;
                }
                b'"' => {
                    i += 1;
                    break;
                }
                c => {
                    val.push(c as char);
                    i += 1;
                }
            }
        }
        out.push((key, val));
    }
    out
}

fn parse_float(s: &str) -> Option<f64> {
    match s {
        "NaN" => Some(f64::NAN),
        "+Inf" => Some(f64::INFINITY),
        "-Inf" => Some(f64::NEG_INFINITY),
        _ => s.parse::<f64>().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"
# HELP ie_sidecar_requests_total Requests by client and status.
# TYPE ie_sidecar_requests_total counter
ie_sidecar_requests_total{client="opencode",status="2xx"} 123
ie_sidecar_requests_total{client="claude",status="2xx"} 45
ie_sidecar_requests_total{client="opencode",status="4xx"} 2
ie_sidecar_prompt_tokens_total 98765
ie_sidecar_completion_tokens_total 4321
ie_sidecar_reasoning_tokens_total 512
ie_sidecar_stripped_tags_total 9
ie_sidecar_retries_total 3
ie_sidecar_ttft_ms_sum 4500.5
ie_sidecar_ttft_ms_count 18
ie_sidecar_decode_tps_sum 640.25
ie_sidecar_decode_tps_count 18
ie_sidecar_request_ms_sum 120000
ie_sidecar_request_ms_count 18
some_gauge 42.0 1700000000000
"#;

    #[test]
    fn parses_comments_and_blank_lines() {
        let m = parse(BODY);
        assert!(!m.samples.is_empty());
    }

    #[test]
    fn sums_labeled_counters() {
        let m = parse(BODY);
        assert_eq!(m.sum("ie_sidecar_requests_total"), 170.0);
        assert_eq!(m.sum("ie_sidecar_prompt_tokens_total"), 98765.0);
    }

    #[test]
    fn reads_label_value() {
        let m = parse(BODY);
        assert_eq!(
            m.with_label("ie_sidecar_requests_total", "client", "claude"),
            Some(45.0)
        );
        assert_eq!(
            m.with_label("ie_sidecar_requests_total", "status", "4xx"),
            Some(2.0)
        );
        assert_eq!(
            m.with_label("ie_sidecar_requests_total", "client", "nope"),
            None
        );
    }

    #[test]
    fn reads_summary_pairs() {
        let m = parse(BODY);
        assert_eq!(m.sum_count("ie_sidecar_ttft_ms"), Some((4500.5, 18.0)));
        assert_eq!(m.sum_count("ie_sidecar_missing"), None);
    }

    #[test]
    fn parses_timestamps() {
        let m = parse(BODY);
        let g = m.samples.iter().find(|m| m.name == "some_gauge").unwrap();
        assert_eq!(g.value, 42.0);
        assert_eq!(g.timestamp_ms, Some(1700000000000));
    }

    #[test]
    fn parses_special_floats() {
        let m = parse("x NaN\ny +Inf\nz -Inf\n");
        assert!(m.sample("x").unwrap().is_nan());
        assert_eq!(m.sample("y"), Some(f64::INFINITY));
        assert_eq!(m.sample("z"), Some(f64::NEG_INFINITY));
    }

    #[test]
    fn handles_escaped_labels() {
        let m = parse(r#"m{l="a\"b\nc"} 1"#);
        assert_eq!(
            m.samples[0].labels,
            vec![("l".to_string(), "a\"b\nc".to_string())]
        );
    }

    #[test]
    fn skips_malformed_lines() {
        let m = parse("not a metric\n# comment\nm{ 1\nm 2\n");
        assert_eq!(m.samples.len(), 1);
        assert_eq!(m.samples[0].value, 2.0);
    }
}
