//! HTTP model backend, behind the `api` feature.
//!
//! Speaks the OpenAI-compatible `/chat/completions` shape, which covers hosted
//! providers and `llama-server` alike. It exists for the local-vs-API comparison:
//! both sides go through [`crate::pool`] and the same [`crate::prompt`] and
//! [`crate::parse`], so the only difference between the two columns of that
//! comparison is which runtime answered — not two separate pipelines, one of which
//! was built to lose.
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

use crate::prompt::Prompt;
use crate::runtime::{ModelRuntime, RuntimeError};
use serde_json::{json, Value};
use std::time::Duration;

/// Environment variable holding the API key. Never a config field and never
/// logged: `name()` goes into every audit entry, and an audit trail that leaks a
/// credential is worse than no audit trail.
pub const KEY_ENV: &str = "SCG_API_KEY";
/// Model id, e.g. `qwen2.5-3b-instruct`.
pub const MODEL_ENV: &str = "SCG_API_MODEL";

#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Base URL up to but excluding `/chat/completions`.
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
    /// Zero by default.
    ///
    /// Not a quality setting — a reproducibility one. Every score lands in an audit
    /// entry that is supposed to explain a decision, and a decision that cannot be
    /// re-derived from its recorded context is not an explanation. Sampling
    /// temperature would also make the eval numbers move between runs on an
    /// unchanged dataset, which makes any comparison meaningless.
    pub temperature: f32,
}

impl ApiConfig {
    /// Build from a base URL, taking model and credential from the environment.
    pub fn new(base_url: &str) -> Self {
        let base_url = base_url.trim_end_matches('/').to_string();
        ApiConfig {
            base_url,
            model: std::env::var(MODEL_ENV).unwrap_or_else(|_| "local-model".to_string()),
            api_key: std::env::var(KEY_ENV).ok().filter(|k| !k.trim().is_empty()),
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
                "api backend needs a base url, e.g. `api:http://127.0.0.1:8080/v1`".to_string(),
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
        // Host and model, no path and no credential.
        let host = match self.cfg.base_url.split("://").nth(1) {
            Some(rest) => match rest.split('/').next() {
                Some(h) => h.to_string(),
                None => rest.to_string(),
            },
            None => self.cfg.base_url.clone(),
        };
        format!("api:{host}/{}", self.cfg.model)
    }

    fn complete(&mut self, prompt: &Prompt, max_tokens: usize) -> Result<String, RuntimeError> {
        let url = format!("{}/chat/completions", self.cfg.base_url);
        let body = json!({
            "model": self.cfg.model,
            "temperature": self.cfg.temperature,
            "max_tokens": max_tokens,
            "messages": [
                {"role": "system", "content": prompt.system},
                {"role": "user", "content": prompt.user},
            ],
        });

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
            // The body is included because a 400 from a chat endpoint almost always
            // explains itself, and an operator reading the audit log should not have
            // to reproduce the call to find out why.
            return Err(RuntimeError::Backend(format!(
                "HTTP {status}: {}",
                crate::clip_chars(text.trim(), 200)
            )));
        }

        let value: Value = serde_json::from_str(&text)
            .map_err(|e| RuntimeError::Backend(format!("response was not JSON: {e}")))?;

        // Navigated field by field rather than deserialised into a struct, because
        // "OpenAI-compatible" is a family resemblance rather than a specification and
        // a missing optional field should not discard an otherwise usable answer.
        let content = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .and_then(|choice| choice.get("message"))
            .and_then(|message| message.get("content"))
            .and_then(Value::as_str);

        match content {
            Some(c) if !c.trim().is_empty() => Ok(c.to_string()),
            Some(_) => Err(RuntimeError::Empty),
            None => {
                // Some providers report a refusal or a filter here instead of
                // content. Reported as a backend error rather than parsed, so the
                // audit entry says "the provider declined" rather than "the model
                // said something unparseable".
                let hint = value
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str);
                match hint {
                    Some(msg) => Err(RuntimeError::Backend(format!(
                        "provider error: {}",
                        crate::clip_chars(msg, 200)
                    ))),
                    None => Err(RuntimeError::Backend(format!(
                        "no choices[0].message.content in response: {}",
                        crate::clip_chars(text.trim(), 200)
                    ))),
                }
            }
        }
    }
}
