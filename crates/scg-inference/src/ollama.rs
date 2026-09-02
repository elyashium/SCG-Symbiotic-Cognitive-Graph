//! Plain-HTTP model backend. **Compiled unconditionally, and adds no dependency.**
//!
//! Named for the default endpoint rather than for a vendor: any OpenAI-compatible
//! server reachable over `http://` goes through this type — Ollama, `llama-server`,
//! LM Studio, vLLM, text-generation-webui. The wire format is
//! [`crate::openai`]; the transport is [`crate::http`], which is `std::net`.
//!
//! ## Why this exists when [`crate::api`] already speaks the same protocol
//!
//! Because `api` is not buildable everywhere. It pulls `reqwest`, `reqwest` pulls
//! `rustls`, and `rustls`'s default crypto provider compiles C and assembly — so a
//! machine without a C toolchain cannot have a model at all, and the whole system
//! degrades to the rule engine on exactly the machines most likely to be running the
//! demo.
//!
//! The way out is that a *local* model server listens on plain `http://127.0.0.1`,
//! and there is no TLS to do on loopback. Dropping TLS drops the entire dependency
//! chain: no `rustls`, no `ring`, no `aws-lc-rs`, no `cc`, no CMake. What is left is
//! an HTTP/1.1 request over a `TcpStream`, which is a few hundred lines and is
//! [`crate::http`].
//!
//! So this backend is the one that makes "small language models" true in the default
//! build rather than in a footnote. [`crate::api`] keeps its reason to exist — it is
//! the hosted column of the local-vs-hosted comparison, and TLS is not optional
//! against a real provider — but it is no longer the only way to reach a model.
//!
//! ## Blocking, on purpose
//!
//! Same reasoning as [`crate::api`], and it is not weakened by the transport being
//! hand-rolled: a network wait is exactly as harmful to the async executor as token
//! generation. [`OllamaRuntime`] is constructed by the pool's factory *on a worker
//! thread* and `complete` is called from that thread, which has no tokio context.
//! The queueing and shedding behaviour is therefore identical to every other
//! backend, which is what makes their latencies comparable at all.

use crate::http::{self, HttpError, HttpUrl};
use crate::openai;
use crate::prompt::Prompt;
use crate::runtime::{ModelRuntime, RuntimeError};
use std::time::Duration;

/// Ollama's default OpenAI-compatible base.
pub const OLLAMA_CHAT_BASE: &str = "http://127.0.0.1:11434/v1";

/// Ollama's native embeddings route, which every Ollama install has.
///
/// Not `/v1/embeddings`: the OpenAI-compatible embeddings route arrived later than
/// the chat one, so pointing at the native route works on more installs. Both wire
/// formats are handled — see [`EmbedWire`].
pub const OLLAMA_EMBED_ENDPOINT: &str = "http://127.0.0.1:11434/api/embeddings";

/// Overrides the embedding model.
pub const EMBED_MODEL_ENV: &str = "SCG_EMBED_MODEL";

/// Default embedding model. 768-dimensional, and small.
///
/// Needs its own `ollama pull`; a chat model is not an embedding model and asking one
/// for a vector produces a 400, not a bad vector. The dimensionality is not hardcoded
/// anywhere — [`OllamaEmbedder::probe_dim`] asks the server, because a wrong constant
/// here would silently mismatch the index and `cosine_similarity` maps a length
/// mismatch to `0.0`, which reads as "nothing is similar" rather than as an error.
pub const DEFAULT_EMBED_MODEL: &str = "nomic-embed-text";

/// Request deadline for a chat completion.
///
/// Deliberately equal to `crate::scorer::DEFAULT_BUDGET`, not larger. The scorer stops
/// waiting at its budget; if the socket kept reading past that, the worker would stay
/// occupied producing an answer with nobody left to receive it, and the next node to
/// ask would be shed for a queue that is full of abandoned work. Sized *below* the
/// engine's `inference_timeout` for the same reason one layer up.
///
/// A 3B model on a cold CPU can exceed this. That surfaces as `NeedsHumanReview` with
/// a timeout reason — visibly slow, which is the correct thing for it to look like —
/// and the field is public so a caller that wants a slower model can raise both.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Request deadline for embedding one chunk.
///
/// Much shorter than a completion, because embedding is a single forward pass with no
/// generation loop. Ingestion embeds every chunk in a document, so a stalled server
/// has to fail fast or a 200-chunk file becomes an hour of waiting.
pub const DEFAULT_EMBED_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct OllamaConfig {
    /// Base URL up to but excluding `/chat/completions`.
    pub base_url: String,
    pub model: String,
    /// Sent as a bearer token when present. Loopback servers ignore it; a LAN proxy
    /// in front of one may not.
    pub api_key: Option<String>,
    pub timeout: Duration,
    /// Zero by default — see [`openai::chat_body`] for why that is a
    /// reproducibility requirement rather than a quality preference.
    pub temperature: f32,
}

impl OllamaConfig {
    /// The `ollama` and `ollama:<model>` specs.
    ///
    /// An empty `model` falls back to `SCG_API_MODEL`, then to
    /// [`openai::DEFAULT_MODEL`] — which Ollama will reject by name, since it routes
    /// on that string. That rejection is the intended outcome: "model
    /// 'local-model' not found" tells you to name a model, whereas defaulting to
    /// some particular model would quietly measure something you did not choose.
    pub fn local(model: &str) -> Self {
        OllamaConfig {
            base_url: OLLAMA_CHAT_BASE.to_string(),
            model: resolve_model(model),
            api_key: openai::usable_key(std::env::var(openai::KEY_ENV).ok()),
            timeout: DEFAULT_TIMEOUT,
            temperature: 0.0,
        }
    }

    /// The `http://host:port/path[#model]` spec.
    ///
    /// The `#model` suffix is SCG's own syntax, not a URL fragment, and it is split
    /// off *before* the URL is parsed — a fragment left attached would end up in the
    /// request target and 404.
    pub fn from_url(spec: &str) -> Self {
        let (url, model) = match spec.rsplit_once('#') {
            Some((u, m)) => (u, m),
            None => (spec, ""),
        };
        OllamaConfig {
            base_url: url.trim().trim_end_matches('/').to_string(),
            model: resolve_model(model),
            api_key: openai::usable_key(std::env::var(openai::KEY_ENV).ok()),
            timeout: DEFAULT_TIMEOUT,
            temperature: 0.0,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// A named model wins over the environment, which wins over the placeholder.
fn resolve_model(named: &str) -> String {
    let named = named.trim();
    if named.is_empty() {
        openai::model_from_env()
    } else {
        named.to_string()
    }
}

pub struct OllamaRuntime {
    cfg: OllamaConfig,
    /// Resolved once at construction, so a malformed URL is one error at startup
    /// rather than one per node for the length of a run.
    chat: HttpUrl,
}

impl OllamaRuntime {
    pub fn new(cfg: &OllamaConfig) -> Result<Self, RuntimeError> {
        if cfg.base_url.trim().is_empty() {
            return Err(RuntimeError::Unavailable(format!(
                "http backend needs a base url, e.g. `{OLLAMA_CHAT_BASE}`"
            )));
        }
        let base = HttpUrl::parse(&cfg.base_url).map_err(config_error)?;
        Ok(OllamaRuntime {
            chat: join(&base, "/chat/completions"),
            cfg: cfg.clone(),
        })
    }

    /// Ask the server what it is serving.
    ///
    /// A cheap liveness check that fails with "is the model server running?" instead
    /// of letting the first scored node discover it. Returns the raw body; the caller
    /// decides what to do with it, because the listing shape differs between servers
    /// and parsing it is not worth a second schema.
    pub fn probe(&self) -> Result<String, RuntimeError> {
        // `/models` is the OpenAI-compatible listing, the one read-only route every
        // server in this family implements.
        let url = join_from_base(&self.cfg.base_url, "/models").map_err(config_error)?;
        http::get(&url, self.cfg.api_key.as_deref(), self.cfg.timeout).or_else(|e| match e {
            // A server that answers this route with 404 is still a server that
            // answered, which is the only thing being asked. Reaching a listening
            // socket is the check; the body is a bonus.
            HttpError::Status { code, .. } if code == 404 || code == 405 => Ok(String::from("{}")),
            other => Err(backend_error(other)),
        })
    }
}

impl ModelRuntime for OllamaRuntime {
    fn name(&self) -> String {
        // Host and model. No path, no query, no credential — this string lands in
        // every audit entry this backend produces.
        format!("http:{}/{}", self.chat.authority(), self.cfg.model)
    }

    fn complete(&mut self, prompt: &Prompt, max_tokens: usize) -> Result<String, RuntimeError> {
        let body = openai::chat_body(&self.cfg.model, self.cfg.temperature, max_tokens, prompt);
        let body = serde_json::to_string(&body)
            .map_err(|e| RuntimeError::Backend(format!("could not serialise request: {e}")))?;

        let raw = http::post_json(
            &self.chat,
            &body,
            self.cfg.api_key.as_deref(),
            self.cfg.timeout,
        )
        .map_err(backend_error)?;

        openai::extract_content(&raw)
    }
}

/// Which request shape an embeddings endpoint expects.
///
/// Ollama's native `/api/embeddings` takes `{"model", "prompt"}`; the OpenAI route
/// takes `{"model", "input"}`. Sending both keys at once would work on servers that
/// ignore unknown fields and 400 on the ones that reject them, so the shape is chosen
/// from the path instead of guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedWire {
    OllamaNative,
    OpenAi,
}

impl EmbedWire {
    /// `/api/embed…` is Ollama's own; anything else is assumed OpenAI-shaped.
    pub fn for_path(path: &str) -> EmbedWire {
        if path.to_ascii_lowercase().contains("/api/embed") {
            EmbedWire::OllamaNative
        } else {
            EmbedWire::OpenAi
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmbedConfig {
    /// Full endpoint, including the route.
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
}

impl EmbedConfig {
    /// Ollama's native route with the model from `SCG_EMBED_MODEL`.
    pub fn local(model: &str) -> Self {
        let model = model.trim();
        EmbedConfig {
            endpoint: OLLAMA_EMBED_ENDPOINT.to_string(),
            model: if model.is_empty() {
                std::env::var(EMBED_MODEL_ENV)
                    .unwrap_or_else(|_| DEFAULT_EMBED_MODEL.to_string())
            } else {
                model.to_string()
            },
            api_key: openai::usable_key(std::env::var(openai::KEY_ENV).ok()),
            timeout: DEFAULT_EMBED_TIMEOUT,
        }
    }

    /// `http://host:port/route[#model]`.
    pub fn from_url(spec: &str) -> Self {
        let (url, model) = match spec.rsplit_once('#') {
            Some((u, m)) => (u, m),
            None => (spec, ""),
        };
        let mut cfg = EmbedConfig::local(model);
        cfg.endpoint = url.trim().to_string();
        cfg
    }
}

/// Turns text into a vector by asking a model server.
///
/// `&self`, not `&mut self`, and deliberately not a [`ModelRuntime`]: there is no KV
/// cache and no per-thread state, so one of these is shared across the ingestion
/// pipeline rather than built per worker. It is still **blocking**, and the same rule
/// applies — call it from a `std::thread`, never from a tokio task.
pub struct OllamaEmbedder {
    url: HttpUrl,
    wire: EmbedWire,
    cfg: EmbedConfig,
}

impl OllamaEmbedder {
    pub fn new(cfg: &EmbedConfig) -> Result<Self, RuntimeError> {
        if cfg.endpoint.trim().is_empty() {
            return Err(RuntimeError::Unavailable(format!(
                "embeddings backend needs an endpoint, e.g. `{OLLAMA_EMBED_ENDPOINT}`"
            )));
        }
        let url = HttpUrl::parse(&cfg.endpoint).map_err(config_error)?;
        Ok(OllamaEmbedder {
            wire: EmbedWire::for_path(&url.path),
            url,
            cfg: cfg.clone(),
        })
    }

    /// Host and model, for the record of how a chunk was placed.
    pub fn name(&self) -> String {
        format!("http:{}/{}", self.url.authority(), self.cfg.model)
    }

    pub fn model(&self) -> &str {
        &self.cfg.model
    }

    /// Embed one string. Blocking.
    pub fn embed(&self, text: &str) -> Result<Vec<f32>, RuntimeError> {
        if text.trim().is_empty() {
            // Not sent. An empty input earns either a 400 or a zero vector depending
            // on the server, and a zero vector placed in the index is a chunk that
            // matches nothing while looking like it was placed.
            return Err(RuntimeError::Empty);
        }
        let body = match self.wire {
            EmbedWire::OllamaNative => serde_json::json!({
                "model": self.cfg.model,
                "prompt": text,
            }),
            EmbedWire::OpenAi => openai::embed_body(&self.cfg.model, text),
        };
        let body = serde_json::to_string(&body)
            .map_err(|e| RuntimeError::Backend(format!("could not serialise request: {e}")))?;

        let raw = http::post_json(
            &self.url,
            &body,
            self.cfg.api_key.as_deref(),
            self.cfg.timeout,
        )
        .map_err(backend_error)?;

        openai::extract_embedding(&raw)
    }

    /// Ask the server for the model's dimensionality by embedding one short string.
    ///
    /// The alternative is a table of model names and dimensions, which is wrong the
    /// moment someone pulls a model that is not in it — and wrong here means every
    /// cosine comparison against a mismatched vector silently returns `0.0`, i.e.
    /// "nothing is similar", i.e. an index that looks populated and answers nothing.
    /// One round trip at startup is cheaper than that failure mode.
    pub fn probe_dim(&self) -> Result<usize, RuntimeError> {
        self.embed("dimension probe").map(|v| v.len())
    }
}

/// A URL that cannot be parsed is a configuration fault, not a model fault.
///
/// `Unavailable` rather than `Backend`, which matters: the pool treats `Unavailable`
/// from the factory as fatal at construction, so a typo in a base URL stops the run
/// at startup instead of turning into one `NeedsHumanReview` per node — a run that
/// completes, reports nothing but reviews, and looks like a model that could not
/// decide.
fn config_error(e: HttpError) -> RuntimeError {
    RuntimeError::Unavailable(e.to_string())
}

/// Everything that can go wrong once a request is on the wire.
fn backend_error(e: HttpError) -> RuntimeError {
    match e {
        // Reachable from `complete` only if the credential is unusable, which is a
        // configuration problem that happens to be discovered late.
        HttpError::Url(why) => RuntimeError::Unavailable(why),
        HttpError::Io(why) => RuntimeError::Backend(why),
        HttpError::Protocol(why) => RuntimeError::Backend(why),
        HttpError::Status { code, body } => {
            // Prefer the provider's own message. Ollama's 404 for an unpulled model
            // says "try pulling it first", which is the entire fix; the generic
            // "HTTP 404" would send someone to check their URL instead.
            let detail = match openai::error_hint(&body) {
                Some(msg) => msg,
                None => crate::clip_chars(body.trim(), 200),
            };
            RuntimeError::Backend(format!("HTTP {code}: {detail}"))
        }
    }
}

/// `base` + `suffix`, collapsing the slash between them.
fn join(base: &HttpUrl, suffix: &str) -> HttpUrl {
    let stem = base.path.trim_end_matches('/');
    base.with_path(&format!("{stem}{suffix}"))
}

fn join_from_base(base_url: &str, suffix: &str) -> Result<HttpUrl, HttpError> {
    HttpUrl::parse(base_url).map(|u| join(&u, suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Built by hand rather than through `OllamaConfig::local`, which reads the
    /// environment — a test that passes or fails depending on whether
    /// `SCG_API_MODEL` happens to be exported is not a test.
    fn cfg(base_url: &str) -> OllamaConfig {
        OllamaConfig {
            base_url: base_url.to_string(),
            model: "qwen2.5:3b-instruct".to_string(),
            api_key: Some("sk-do-not-log-me".to_string()),
            timeout: Duration::from_millis(200),
            temperature: 0.0,
        }
    }

    #[test]
    fn the_default_base_reaches_ollamas_chat_route() {
        let rt = OllamaRuntime::new(&cfg(OLLAMA_CHAT_BASE)).expect("runtime");
        assert_eq!(rt.chat.host, "127.0.0.1");
        assert_eq!(rt.chat.port, 11434);
        assert_eq!(rt.chat.path, "/v1/chat/completions");
    }

    #[test]
    fn a_trailing_slash_does_not_produce_a_double_slashed_route() {
        // `//chat/completions` is routed by some gateways and 404'd by others — a
        // backend error that reads as a model problem.
        let rt = OllamaRuntime::new(&cfg("http://127.0.0.1:11434/v1/")).expect("runtime");
        assert_eq!(rt.chat.path, "/v1/chat/completions");
    }

    #[test]
    fn a_root_base_still_yields_a_rooted_path() {
        let rt = OllamaRuntime::new(&cfg("http://127.0.0.1:8080")).expect("runtime");
        assert_eq!(rt.chat.path, "/chat/completions");
    }

    #[test]
    fn the_audit_name_carries_the_model_and_never_the_credential() {
        let rt = OllamaRuntime::new(&cfg("http://127.0.0.1:11434/v1")).expect("runtime");
        let name = rt.name();
        assert_eq!(name, "http:127.0.0.1:11434/qwen2.5:3b-instruct");
        assert!(!name.contains("sk-"), "{name}");
        // The path is dropped too, not just the credential: a path can carry a
        // tenant id.
        assert!(!name.contains("/v1"), "{name}");
    }

    #[test]
    fn a_missing_base_url_is_refused_at_construction() {
        match OllamaRuntime::new(&cfg("   ")) {
            Err(RuntimeError::Unavailable(why)) => assert!(why.contains("base url"), "{why}"),
            other => panic!("expected Unavailable: {:?}", other.map(|r| r.name())),
        }
    }

    #[test]
    fn an_https_base_is_refused_at_construction_and_names_the_way_out() {
        // The whole point of this backend is that it has no TLS. Discovering that
        // per-node at scoring time would produce a run full of reviews.
        match OllamaRuntime::new(&cfg("https://api.example.com/v1")) {
            Err(RuntimeError::Unavailable(why)) => {
                assert!(why.contains("--features api"), "{why}")
            }
            other => panic!("expected Unavailable: {:?}", other.map(|r| r.name())),
        }
    }

    #[test]
    fn the_model_suffix_is_split_off_before_the_url_is_parsed() {
        // Left attached, `#qwen` would land in the request target and 404.
        let c = OllamaConfig::from_url("http://127.0.0.1:8080/v1#qwen2.5-3b");
        assert_eq!(c.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(c.model, "qwen2.5-3b");
        let rt = OllamaRuntime::new(&c).expect("runtime");
        assert_eq!(rt.chat.path, "/v1/chat/completions");
    }

    #[test]
    fn a_model_name_containing_colons_survives_the_spec() {
        // `ollama:qwen2.5:3b-instruct` — the tag separator is a colon too, so a
        // parser that split on every colon would ask for the model `qwen2.5`.
        let c = OllamaConfig::local("qwen2.5:3b-instruct");
        assert_eq!(c.model, "qwen2.5:3b-instruct");
        assert_eq!(c.base_url, OLLAMA_CHAT_BASE);
    }

    #[test]
    fn temperature_defaults_to_zero_so_a_rerun_reproduces() {
        assert_eq!(OllamaConfig::local("m").temperature, 0.0);
        assert_eq!(OllamaConfig::from_url("http://h:1/v1#m").temperature, 0.0);
    }

    #[test]
    fn the_embedding_wire_is_chosen_from_the_route_rather_than_guessed() {
        assert_eq!(
            EmbedWire::for_path("/api/embeddings"),
            EmbedWire::OllamaNative
        );
        assert_eq!(EmbedWire::for_path("/api/embed"), EmbedWire::OllamaNative);
        assert_eq!(EmbedWire::for_path("/v1/embeddings"), EmbedWire::OpenAi);
    }

    #[test]
    fn the_native_embedder_defaults_to_a_route_every_ollama_install_has() {
        let e = OllamaEmbedder::new(&EmbedConfig {
            endpoint: OLLAMA_EMBED_ENDPOINT.to_string(),
            model: "nomic-embed-text".to_string(),
            api_key: None,
            timeout: Duration::from_millis(200),
        })
        .expect("embedder");
        assert_eq!(e.wire, EmbedWire::OllamaNative);
        assert_eq!(e.name(), "http:127.0.0.1:11434/nomic-embed-text");
    }

    #[test]
    fn embedding_empty_text_is_refused_locally_rather_than_sent() {
        // A zero vector in the index is a chunk that matches nothing while looking
        // like it was placed somewhere.
        let e = OllamaEmbedder::new(&EmbedConfig {
            endpoint: OLLAMA_EMBED_ENDPOINT.to_string(),
            model: "m".to_string(),
            api_key: None,
            timeout: Duration::from_millis(200),
        })
        .expect("embedder");
        assert_eq!(e.embed("   \n "), Err(RuntimeError::Empty));
    }

    #[test]
    fn a_providers_own_message_survives_into_the_error() {
        // The realistic first failure: the model was never pulled. "try pulling it
        // first" is the entire fix, and a generic "HTTP 404" would send someone to
        // check their URL instead.
        let err = backend_error(HttpError::Status {
            code: 404,
            body: r#"{"error":{"message":"model \"qwen9\" not found, try pulling it first"}}"#
                .to_string(),
        });
        match err {
            RuntimeError::Backend(why) => {
                assert!(why.contains("HTTP 404"), "{why}");
                assert!(why.contains("try pulling it first"), "{why}");
            }
            other => panic!("expected Backend: {other:?}"),
        }
    }

    #[test]
    fn a_bad_url_is_fatal_at_construction_not_per_node() {
        // `Unavailable` is what the pool treats as fatal. Classified as `Backend`
        // instead, a typo would produce a completed run reporting nothing but
        // reviews, which looks like a model that could not decide.
        assert!(matches!(
            config_error(HttpError::Url("nope".to_string())),
            RuntimeError::Unavailable(_)
        ));
        assert!(matches!(
            backend_error(HttpError::Io("connection refused".to_string())),
            RuntimeError::Backend(_)
        ));
    }

    #[test]
    fn an_unreachable_server_is_an_error_rather_than_a_panic() {
        // Port 1 on loopback: nothing listens there, and the refusal is immediate on
        // every platform, so this stays hermetic and fast. Constraint 2 says the
        // whole path from external input to outcome cannot panic, and "the server is
        // not running" is the most likely external condition there is.
        let mut rt = OllamaRuntime::new(&cfg("http://127.0.0.1:1/v1")).expect("runtime");
        let p = Prompt {
            system: "s".to_string(),
            user: "u".to_string(),
        };
        match rt.complete(&p, 16) {
            Err(RuntimeError::Backend(why)) => {
                assert!(why.contains("127.0.0.1:1"), "{why}");
                assert!(why.contains("model server running"), "{why}");
            }
            other => panic!("expected a Backend error: {other:?}"),
        }
    }
}
