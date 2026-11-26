//! HTTPS model backend over `reqwest`, behind the `api` feature.
//!
//! Speaks the same OpenAI-compatible `/chat/completions` shape as [`crate::ollama`],
//! and speaks it through the same code: [`crate::openai`] builds the request and
//! reads the response for both. The only thing this module adds is TLS.
//!
//! ## What it is for, now that the default build can reach a model
//!
//! [`crate::ollama`] covers plain HTTP with no dependencies, which is every local
//! model server. This module covers the case that one cannot: a hosted provider,
//! which is HTTPS-only and where a hand-rolled TCP client would have to become a TLS
//! implementation. It is the hosted column of the local-vs-hosted comparison and
//! nothing else — if you are not running that comparison, you do not need this
//! feature and `cargo build --workspace` does not build it.
//!
//! That division is also why the request and response handling is shared rather than
//! written twice. Both columns of that comparison must differ *only* in which model
//! answered. Two parsers drift, and a drifted parser turns "which model is better"
//! into "which parser was more forgiving" while still printing a number.
//!
//! ## Why the *blocking* client
//!
//! It looks backwards in an async codebase, and it is deliberate.
//! `reqwest::blocking` must not be used from inside an async runtime, and here it
//! never is: the runtime is constructed by the pool's factory *on a worker thread*
//! and `complete` is called on that same thread, which has no tokio context. Using
//! the async client instead would mean either blocking on a future from a sync
//! context — the thing that panics — or making `ModelRuntime` async and putting
//! network waits back on the executor, which defeats the pool.
//!
//! The upshot is that the pool's queue and shed behaviour apply identically to a
//! remote model, so latency measurements between the two backends are comparable.

use crate::openai;
use crate::prompt::Prompt;
use crate::runtime::{ModelRuntime, RuntimeError};
use std::time::Duration;

/// Environment variable holding the API key. Never a config field and never logged.
pub use crate::openai::KEY_ENV;
/// Model id, e.g. `qwen2.5-3b-instruct`.
pub use crate::openai::MODEL_ENV;

#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Base URL up to but excluding `/chat/completions`.
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
    /// Zero by default — see [`openai::chat_body`] for why that is a
    /// reproducibility requirement rather than a quality preference.
    pub temperature: f32,
}

impl ApiConfig {
    /// Build from a base URL, taking model and credential from the environment.
    pub fn new(base_url: &str) -> Self {
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        ApiConfig {
            base_url,
            model: openai::model_from_env(),
            api_key: openai::usable_key(std::env::var(openai::KEY_ENV).ok()),
            timeout: Duration::from_secs(30),
            temperature: 0.0,
        }
    }
}

pub struct ApiRuntime {
    client: reqwest::blocking::Client,
    cfg: ApiConfig,
}

impl ApiRuntime {
    /// Construct the client. Called on the worker thread by the pool's factory —
    /// see the module doc on why that matters.
    pub fn new(cfg: &ApiConfig) -> Result<Self, RuntimeError> {
        if cfg.base_url.is_empty() {
            return Err(RuntimeError::Unavailable(
                "api backend needs a base url, e.g. `api:https://api.example.com/v1`".to_string(),
            ));
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(cfg.timeout)
            .build()
            .map_err(|e| RuntimeError::Unavailable(format!("could not build HTTP client: {e}")))?;
        Ok(ApiRuntime {
            client,
            cfg: cfg.clone(),
        })
    }
}

impl ModelRuntime for ApiRuntime {
    fn name(&self) -> String {
        // Host and model, no path and no credential. `host_only` is shared with the
        // plain-HTTP backend and tested in the default build, so this claim is not
        // resting on a feature flag most machines never compile.
        format!(
            "api:{}/{}",
            openai::host_only(&self.cfg.base_url),
            self.cfg.model
        )
    }

    fn complete(&mut self, prompt: &Prompt, max_tokens: usize) -> Result<String, RuntimeError> {
        let url = format!("{}/chat/completions", self.cfg.base_url);
        let body = openai::chat_body(&self.cfg.model, self.cfg.temperature, max_tokens, prompt);

        let mut req = self.client.post(&url).json(&body);
        if let Some(key) = &self.cfg.api_key {
            req = req.bearer_auth(key);
        }

        let response = req
            .send()
            .map_err(|e| RuntimeError::Backend(format!("request failed: {e}")))?;

        let status = response.status();
        let text = response
            .text()
            .map_err(|e| RuntimeError::Backend(format!("could not read response body: {e}")))?;

        if !status.is_success() {
            // The provider's own message where there is one, because a 400 from a
            // chat endpoint almost always explains itself and an operator reading the
            // audit log should not have to reproduce the call to find out why.
            let detail = match openai::error_hint(&text) {
                Some(msg) => msg,
                None => crate::clip_chars(text.trim(), 200),
            };
            return Err(RuntimeError::Backend(format!("HTTP {status}: {detail}")));
        }

        openai::extract_content(&text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Built by hand rather than via `ApiConfig::new`, which reads the environment —
    /// a test that passes or fails depending on whether `SCG_API_MODEL` happens to be
    /// exported is not a test.
    fn cfg(base_url: &str) -> ApiConfig {
        ApiConfig {
            base_url: base_url.to_string(),
            model: "qwen2.5-3b-instruct".to_string(),
            api_key: Some("sk-do-not-log-me".to_string()),
            timeout: Duration::from_secs(5),
            temperature: 0.0,
        }
    }

    #[test]
    fn the_audit_name_carries_the_model_and_never_the_credential() {
        // `name()` is written into every audit entry this backend produces. A leaked
        // key there is worse than no audit trail, and it would be discovered by
        // whoever read the log rather than by whoever wrote it.
        let rt = ApiRuntime::new(&cfg("https://api.example.com/v1")).expect("client");
        let name = rt.name();
        assert_eq!(name, "api:api.example.com/qwen2.5-3b-instruct");
        assert!(!name.contains("sk-"), "{name}");
    }

    #[test]
    fn a_path_or_query_in_the_base_url_is_reduced_to_the_host() {
        let rt = ApiRuntime::new(&cfg("https://gw.example.com/v1?tenant=abc")).expect("client");
        assert_eq!(rt.name(), "api:gw.example.com/qwen2.5-3b-instruct");
    }

    #[test]
    fn a_missing_base_url_is_refused_at_construction() {
        // Before any node has been handed an answer, so the caller can pick a
        // different scorer instead of accumulating one review per node.
        match ApiRuntime::new(&cfg("")) {
            Err(RuntimeError::Unavailable(why)) => assert!(why.contains("base url"), "{why}"),
            other => panic!("expected Unavailable: {:?}", other.map(|r| r.name())),
        }
    }

    #[test]
    fn a_trailing_slash_does_not_produce_a_double_slashed_endpoint() {
        // `{base}/chat/completions` against a base ending in `/` yields `//chat`,
        // which some gateways route and others 404 — a backend error that looks like
        // a model problem.
        let c = ApiConfig::new("https://api.example.com/v1/");
        assert_eq!(c.base_url, "https://api.example.com/v1");
        assert_eq!(
            c.temperature, 0.0,
            "sampling must stay deterministic by default"
        );
    }

    #[test]
    fn this_backend_and_the_plain_http_one_are_distinguishable_in_an_audit_entry() {
        // Both reduce to host and model; the prefix is what says which transport
        // answered. A report comparing the two columns is worthless if a stored
        // decision cannot be attributed to a side.
        let rt = ApiRuntime::new(&cfg("https://api.example.com/v1")).expect("client");
        assert!(rt.name().starts_with("api:"), "{}", rt.name());
    }
}
