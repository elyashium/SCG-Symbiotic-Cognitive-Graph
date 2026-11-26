//! The OpenAI-compatible wire shape, shared by every HTTP backend.
//!
//! Two backends speak it: [`crate::ollama`] over the dependency-free client in
//! [`crate::http`], and [`crate::api`] over `reqwest` when the `api` feature is on.
//! The request building and response reading live **here**, in one place, compiled
//! unconditionally.
//!
//! That is not deduplication for tidiness. Those two backends are the two columns of
//! the local-vs-hosted comparison, and constraint 4 says both sides of a comparison
//! run identical code. Two hand-written response parsers drift, and when they drift
//! the difference between the columns stops being "which model answered" and starts
//! being "which parser was more forgiving". One parser makes that impossible rather
//! than unlikely.
//!
//! It also means the redaction rule — an audit entry gets host and model, never a
//! path, a query, or a credential — is tested in the default build, instead of only
//! under a feature flag that most machines never compile.
//!
//! "OpenAI-compatible" is a family resemblance rather than a specification, so the
//! response is navigated field by field instead of deserialised into a struct. A
//! provider that adds a field, omits an optional one, or reorders `choices` should
//! not turn a usable answer into a parse failure that gets recorded as the model's
//! fault.

use crate::prompt::Prompt;
use crate::runtime::RuntimeError;
use serde_json::{json, Value};

/// Environment variable holding the API key.
///
/// Never a config field and never logged. `ModelRuntime::name()` goes into every
/// audit entry, and an audit trail that leaks a credential is worse than no audit
/// trail.
pub const KEY_ENV: &str = "SCG_API_KEY";

/// Model id, e.g. `qwen2.5:3b-instruct`.
pub const MODEL_ENV: &str = "SCG_API_MODEL";

/// Used when no model is named in the spec and `SCG_API_MODEL` is unset.
///
/// `llama-server` and LM Studio ignore the field and serve whatever is loaded, so a
/// placeholder works there. Ollama does not — it routes on this string — which is
/// why the `ollama:<model>` spec exists and why a 404 from Ollama says so.
pub const DEFAULT_MODEL: &str = "local-model";

/// Model id from the environment, or [`DEFAULT_MODEL`].
///
/// `unwrap_or_else` is the infallible combinator, not a panicking one: this is the
/// single non-test `unwrap`-shaped call in the crate and it has no panicking branch.
pub fn model_from_env() -> String {
    std::env::var(MODEL_ENV).unwrap_or_else(|_| DEFAULT_MODEL.to_string())
}

/// A credential that is present but blank counts as absent.
///
/// An exported-but-empty `SCG_API_KEY` is the shape a half-finished shell profile
/// leaves behind, and sending `Authorization: Bearer ` earns a 401 that reads like a
/// wrong key rather than a missing one.
pub fn usable_key(raw: Option<String>) -> Option<String> {
    raw.filter(|k| !k.trim().is_empty())
}

/// Reduce a base URL to `host:port`.
///
/// Everything after the authority is dropped, which is what makes this safe to put
/// in an audit entry: a path can carry a tenant id and a query string can carry a
/// token.
pub fn host_only(base_url: &str) -> String {
    let after_scheme = match base_url.split("://").nth(1) {
        Some(rest) => rest,
        None => base_url,
    };
    // Authority ends at the first `/`, `?`, or `#`. Userinfo is stripped as well —
    // `https://user:pw@host/v1` must not leave `user:pw` in the log.
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    match authority.rsplit_once('@') {
        Some((_, host)) => host.to_string(),
        None => authority.to_string(),
    }
}

/// Build a `/chat/completions` request body.
///
/// `temperature` is zero everywhere by default, and that is a reproducibility
/// setting rather than a quality one: every score lands in an audit entry meant to
/// explain a decision, and a decision that cannot be re-derived from its recorded
/// context is not an explanation. It would also make eval numbers move between runs
/// on an unchanged dataset, which makes any comparison meaningless.
pub fn chat_body(model: &str, temperature: f32, max_tokens: usize, prompt: &Prompt) -> Value {
    json!({
        "model": model,
        "temperature": temperature,
        "max_tokens": max_tokens,
        // Ollama's OpenAI shim needs this to be told explicitly; without it a small
        // model happily streams commentary before the JSON and every response lands
        // on the unparseable path.
        "stream": false,
        "messages": [
            {"role": "system", "content": prompt.system},
            {"role": "user", "content": prompt.user},
        ],
    })
}

/// Pull the assistant message out of a chat-completions response body.
///
/// Every failure is a [`RuntimeError`] carrying enough to act on, because the layer
/// above turns these into `InferenceOutcome::NeedsHumanReview` with the reason
/// attached — and "the provider declined" and "the model said something
/// unparseable" call for different fixes.
pub fn extract_content(raw: &str) -> Result<String, RuntimeError> {
    let value: Value = serde_json::from_str(raw).map_err(|e| {
        RuntimeError::Backend(format!(
            "response was not JSON: {e} — body began {:?}",
            crate::clip_chars(raw.trim(), 120)
        ))
    })?;

    let content = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str);

    match content {
        Some(c) if !c.trim().is_empty() => Ok(c.to_string()),
        // A present-but-empty completion usually means a stop-token or sampling
        // misconfiguration rather than a fault, which is why `Empty` is its own
        // variant.
        Some(_) => Err(RuntimeError::Empty),
        None => Err(provider_error(&value, raw)),
    }
}

/// Build an OpenAI-compatible `/embeddings` request body.
pub fn embed_body(model: &str, input: &str) -> Value {
    json!({
        "model": model,
        "input": input,
    })
}

/// Pull a single embedding vector out of an embeddings response.
///
/// Accepts both shapes seen in practice: OpenAI's `data[0].embedding` and Ollama's
/// own `/api/embeddings`, which answers with a bare `embedding` array. Handling both
/// here rather than making the caller pick means a base URL pointed at either route
/// works, and a wrong guess produces one clear error instead of a confusing one.
pub fn extract_embedding(raw: &str) -> Result<Vec<f32>, RuntimeError> {
    let value: Value = serde_json::from_str(raw).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("number out of range") {
            RuntimeError::Backend(format!("embedding component was not finite: {msg}"))
        } else {
            RuntimeError::Backend(format!(
                "embeddings response was not JSON: {e} — body began {:?}",
                crate::clip_chars(raw.trim(), 120)
            ))
        }
    })?;

    let array = value
        .get("data")
        .and_then(Value::as_array)
        .and_then(|d| d.first())
        .and_then(|first| first.get("embedding"))
        .or_else(|| value.get("embedding"))
        .and_then(Value::as_array);

    let Some(array) = array else {
        return Err(provider_error(&value, raw));
    };

    let mut out = Vec::with_capacity(array.len());
    for (i, x) in array.iter().enumerate() {
        // `as_f64` covers integers too, which some servers emit for exact zeros.
        let Some(f) = x.as_f64() else {
            return Err(RuntimeError::Backend(format!(
                "embedding component {i} was not a number: {}",
                crate::clip_chars(&x.to_string(), 40)
            )));
        };
        let f = f as f32;
        if !f.is_finite() {
            // A NaN here would silently make every cosine comparison against this
            // vector false, which reads as "nothing is similar" — a placement that
            // looks like a decision but is an arithmetic accident.
            return Err(RuntimeError::Backend(format!(
                "embedding component {i} was not finite"
            )));
        }
        out.push(f);
    }

    if out.is_empty() {
        Err(RuntimeError::Empty)
    } else {
        Ok(out)
    }
}

/// Pull a provider's own explanation out of an error body, if there is one.
///
/// Worth its own function because the most common first failure in the whole system
/// is a 404 for a model that was never pulled, and the server's own text —
/// `model "qwen9" not found, try pulling it first` — *is* the fix. A generic
/// "HTTP 404" would send someone to check their URL instead. The body of a non-2xx
/// response never reaches [`extract_content`], so this is the path that has it.
pub fn error_hint(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw).ok()?;
    hint_from(&value)
}

fn hint_from(value: &Value) -> Option<String> {
    let error = value.get("error")?;
    // `{"error": {"message": "..."}}` and `{"error": "..."}` are both in the wild.
    let text = match error.get("message").and_then(Value::as_str) {
        Some(m) => m.to_string(),
        None => match error.as_str() {
            Some(m) => m.to_string(),
            None => error.to_string(),
        },
    };
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(crate::clip_chars(text, 200))
    }
}

/// Turn a response with no usable payload into the most specific error available.
///
/// Providers report refusals and content filters in an `error` object rather than in
/// `choices`, and that distinction survives into the audit entry: "the provider
/// declined" is an operational problem, "unparseable completion" is a model problem,
/// and conflating them sends whoever reads the log to the wrong place.
fn provider_error(value: &Value, raw: &str) -> RuntimeError {
    match hint_from(value) {
        Some(msg) => RuntimeError::Backend(format!("provider error: {msg}")),
        None => RuntimeError::Backend(format!(
            "no choices[0].message.content and no embedding in response: {}",
            crate::clip_chars(raw.trim(), 200)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt() -> Prompt {
        Prompt {
            system: "you assess risk".to_string(),
            user: "node u1".to_string(),
        }
    }

    #[test]
    fn a_credential_never_survives_into_an_audit_name() {
        // Every one of these is a real URL shape someone will paste into a config.
        assert_eq!(host_only("https://api.example.com/v1"), "api.example.com");
        assert_eq!(
            host_only("http://127.0.0.1:11434/v1?tenant=abc"),
            "127.0.0.1:11434"
        );
        assert_eq!(
            host_only("https://user:sk-secret@api.example.com/v1"),
            "api.example.com"
        );
        assert!(!host_only("https://user:sk-secret@api.example.com/v1").contains("sk-"));
        // No scheme at all, which the built-in client accepts.
        assert_eq!(host_only("127.0.0.1:8080/v1"), "127.0.0.1:8080");
    }

    #[test]
    fn a_blank_credential_is_treated_as_absent_rather_than_sent_empty() {
        assert_eq!(usable_key(None), None);
        assert_eq!(usable_key(Some(String::new())), None);
        assert_eq!(usable_key(Some("   \t ".to_string())), None);
        assert_eq!(
            usable_key(Some("sk-real".to_string())),
            Some("sk-real".to_string())
        );
    }

    #[test]
    fn the_request_body_pins_temperature_to_zero_and_disables_streaming() {
        let body = chat_body("qwen2.5:3b-instruct", 0.0, 256, &prompt());
        assert_eq!(body.get("temperature").and_then(Value::as_f64), Some(0.0));
        // Left on, a small model prefaces the JSON with commentary and every
        // response lands on the unparseable path.
        assert_eq!(body.get("stream").and_then(Value::as_bool), Some(false));
        assert_eq!(
            body.get("model").and_then(Value::as_str),
            Some("qwen2.5:3b-instruct")
        );
        let messages = body.get("messages").and_then(Value::as_array);
        assert_eq!(messages.map(|m| m.len()), Some(2));
    }

    #[test]
    fn a_normal_completion_is_extracted() {
        let raw =
            r#"{"choices":[{"message":{"role":"assistant","content":"{\"fraud_score\":0.8}"}}]}"#;
        assert_eq!(
            extract_content(raw).ok().as_deref(),
            Some("{\"fraud_score\":0.8}")
        );
    }

    #[test]
    fn an_unexpected_extra_field_does_not_discard_a_usable_answer() {
        // "OpenAI-compatible" is a family resemblance. A struct-based deserialise
        // with `deny_unknown_fields` would fail here; navigating fields does not.
        let raw = r#"{"id":"x","usage":{"total_tokens":9},"choices":[
            {"index":0,"finish_reason":"stop","message":{"content":"ok","tool_calls":[]}}]}"#;
        assert_eq!(extract_content(raw).ok().as_deref(), Some("ok"));
    }

    #[test]
    fn an_empty_completion_is_distinguished_from_a_fault() {
        let raw = r#"{"choices":[{"message":{"content":"   "}}]}"#;
        assert_eq!(extract_content(raw), Err(RuntimeError::Empty));
    }

    #[test]
    fn a_provider_refusal_is_reported_as_the_providers_problem() {
        // Not "the model said something unparseable" — that would send whoever reads
        // the audit log to debug a prompt when the fix is a model name.
        let raw = r#"{"error":{"message":"model \"qwen9\" not found, try pulling it first"}}"#;
        match extract_content(raw) {
            Err(RuntimeError::Backend(why)) => {
                assert!(why.contains("provider error"), "{why}");
                assert!(why.contains("not found"), "{why}");
            }
            other => panic!("expected a Backend error: {other:?}"),
        }
    }

    #[test]
    fn non_json_is_a_backend_error_that_shows_what_arrived() {
        // The realistic case: a reverse proxy returning an HTML error page.
        match extract_content("<html><body>502 Bad Gateway</body></html>") {
            Err(RuntimeError::Backend(why)) => assert!(why.contains("not JSON"), "{why}"),
            other => panic!("expected a Backend error: {other:?}"),
        }
    }

    #[test]
    fn both_embedding_response_shapes_decode() {
        // OpenAI-style.
        assert_eq!(
            extract_embedding(r#"{"data":[{"embedding":[0.5,-0.25,0]}]}"#).ok(),
            Some(vec![0.5, -0.25, 0.0])
        );
        // Ollama's native /api/embeddings.
        assert_eq!(
            extract_embedding(r#"{"embedding":[1,2]}"#).ok(),
            Some(vec![1.0, 2.0])
        );
    }

    #[test]
    fn a_non_finite_embedding_component_is_refused() {
        // JSON has no literal NaN, but `1e400` overflows f64 to infinity on parse,
        // and an infinity in a vector poisons every cosine comparison against it.
        match extract_embedding(r#"{"embedding":[1e400,2]}"#) {
            Err(RuntimeError::Backend(why)) => assert!(why.contains("finite"), "{why}"),
            other => panic!("expected a Backend error: {other:?}"),
        }
    }

    #[test]
    fn an_embedding_of_the_wrong_type_names_the_offending_position() {
        match extract_embedding(r#"{"embedding":[0.1,"oops"]}"#) {
            Err(RuntimeError::Backend(why)) => assert!(why.contains("component 1"), "{why}"),
            other => panic!("expected a Backend error: {other:?}"),
        }
    }

    #[test]
    fn an_empty_embedding_is_empty_rather_than_a_zero_vector() {
        // A zero vector would be silently accepted by cosine similarity (which maps
        // degenerate input to 0.0) and would place every chunk nowhere in particular.
        assert_eq!(
            extract_embedding(r#"{"embedding":[]}"#),
            Err(RuntimeError::Empty)
        );
    }

    #[test]
    fn both_error_body_shapes_yield_the_providers_own_words() {
        // Nested, which is the OpenAI shape.
        assert_eq!(
            error_hint(r#"{"error":{"message":"model not found, try pulling it first"}}"#)
                .as_deref(),
            Some("model not found, try pulling it first")
        );
        // Flat, which several local servers use.
        assert_eq!(
            error_hint(r#"{"error":"no model loaded"}"#).as_deref(),
            Some("no model loaded")
        );
    }

    #[test]
    fn a_body_with_nothing_to_say_yields_no_hint_rather_than_an_empty_one() {
        // The caller falls back to showing the raw body. An empty-string hint would
        // render as `HTTP 404: ` and look like a truncated log line.
        assert_eq!(error_hint(r#"{"error":{"message":"  "}}"#), None);
        assert_eq!(error_hint(r#"{"ok":true}"#), None);
        assert_eq!(error_hint("<html>502</html>"), None);
    }
}
