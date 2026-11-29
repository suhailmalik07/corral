//! Blocking HTTP client for the sidecar's observability endpoints.
//!
//! Uses `ureq` with no TLS/gzip (the sidecar is plain HTTP on loopback), so the
//! dependency footprint stays small. Every failure is a `Result::Err(String)`;
//! nothing here panics.

use std::time::Duration;

use ureq::Agent;

/// Per-request timeout. Two seconds is generous for a loopback poll but keeps a
/// dead sidecar from stalling the (background) poll thread for long.
const TIMEOUT: Duration = Duration::from_secs(2);

pub struct Client {
    agent: Agent,
    base_url: String,
}

impl Client {
    pub fn new(base_url: &str) -> Self {
        let agent = Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .build()
            .new_agent();
        Client {
            agent,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn get_metrics(&self) -> Result<String, String> {
        self.get("/metrics")
    }

    pub fn get_requests(&self, limit: usize) -> Result<String, String> {
        self.get(&format!("/requests?limit={limit}"))
    }

    pub fn get_models(&self) -> Result<String, String> {
        self.get("/v1/models")
    }

    fn get(&self, path: &str) -> Result<String, String> {
        let url = format!("{}{}", self.base_url, path);
        match self.agent.get(&url).call() {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let body = resp.body_mut().read_to_string().unwrap_or_default();
                if (200..300).contains(&status) {
                    Ok(body)
                } else {
                    Err(format!("HTTP {status}"))
                }
            }
            Err(e) => Err(format!("{e}")),
        }
    }
}

/// Extract the loaded model id from a `GET /v1/models` body
/// (`{"data":[{"id":...}]}`).
pub fn parse_model_id(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    v.get("data")?
        .get(0)?
        .get("id")?
        .as_str()
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_model_id() {
        assert_eq!(
            parse_model_id(r#"{"data":[{"id":"qwen2.5-7b"}]}"#),
            Some("qwen2.5-7b".to_string())
        );
        assert_eq!(parse_model_id(r#"{"data":[]}"#), None);
        assert_eq!(parse_model_id(r#"{"error":"x"}"#), None);
        assert_eq!(parse_model_id("not json"), None);
    }

    #[test]
    fn trims_trailing_slash() {
        let c = Client::new("http://127.0.0.1:8090/");
        assert_eq!(c.base_url(), "http://127.0.0.1:8090");
        let c2 = Client::new("http://127.0.0.1:8090");
        assert_eq!(c2.base_url(), "http://127.0.0.1:8090");
    }
}
