//! In-process GGUF inference, behind the `llama` feature.
//!
//! ## Verification status — read this before enabling the feature
//!
//! Every other file in this workspace is checked by `cargo build --workspace`. This
//! one is not, because the default feature set deliberately excludes `llama-cpp-2`
//! — it compiles llama.cpp from source and needs CMake plus a C++ toolchain. So this
//! module is the one place where a renamed method or a changed signature in the
//! binding crate will not surface until someone builds with the feature on:
//!
//! ```text
//! cargo build -p scg-inference --features llama
//! ```
//!
//! That command belongs in any CI that claims to cover this backend. The calls that
//! could drift are deliberately concentrated in [`ffi`] — four short functions — so
//! that adapting to a binding change is a local edit rather than a rewrite. The
//! *architecture* around them is the part that carries the design constraints, and it
//! holds regardless of how the binding spells things.
//!
//! ## What the architecture is for
//!
//! **`LlamaBackend::init()` is process-global.** It initialises llama.cpp's own
//! state and a second call fails. With N workers, N calls to it would mean N-1
//! workers failing to start, for a reason whose error message reads like a missing
//! model. Hence [`backend`] and its `OnceLock`.
//!
//! **Weights are shared; the KV cache is not.** Weights are read-only after load, so
//! one `LlamaModel` serves every worker — loading per worker would multiply several
//! gigabytes by N for nothing. A context *is* mutated by generation and cannot be
//! shared, so each worker gets its own. That split is exactly why
//! [`crate::runtime::ModelRuntime`] takes `&mut self` and why [`crate::pool`] takes a
//! factory rather than a ready-made runtime. It is also the pattern llama.cpp's own
//! server uses; nothing here is novel.
//!
//! **A context is created once per worker, not once per call.** Allocating a KV cache
//! is hundreds of megabytes of work at a 2048-token window; doing it per scoring call
//! would dominate the latency the pool exists to manage. The cache is cleared between
//! calls instead, which is what makes each decision independent of the one before it
//! — necessary if an audit entry is going to claim a score came from one node's
//! context.
//!
//! Sampling is greedy. Not for quality: for reproducibility. A stored decision that
//! cannot be re-derived from its recorded `ScoringContext` is not an explanation, and
//! temperature would also make eval numbers drift between runs on an unchanged
//! dataset, which would make every comparison in the report meaningless.

use crate::prompt::Prompt;
use crate::runtime::{ModelRuntime, RuntimeError};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::{AddBos, LlamaModel, Special};
use llama_cpp_2::token::LlamaToken;

/// Context window. Must comfortably exceed the largest prompt
/// [`crate::prompt::build`] can produce plus [`crate::prompt::MAX_RESPONSE_TOKENS`].
pub const DEFAULT_N_CTX: u32 = 2048;
/// Batch size for prompt ingestion.
pub const DEFAULT_N_BATCH: u32 = 512;
/// Floor on the context window, so a mistyped config cannot produce a window that
/// rejects every prompt.
const MIN_N_CTX: u32 = 512;

/// How to frame the prompt for the loaded model.
///
/// Chosen explicitly rather than read from GGUF metadata, because a *silently* wrong
/// chat template is one of the most expensive mistakes available here: the model
/// still answers, the answers are just worse, and the eval report attributes that to
/// the model rather than to the framing. A wrong setting that is written down is at
/// least visible in the config that produced the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatTemplate {
    /// `<|im_start|>role\ncontent<|im_end|>` — Qwen, and most small instruct models.
    ChatMl,
    /// Llama-3 header blocks.
    Llama3,
    /// System and user concatenated, no special tokens. For base models, and for
    /// measuring how much of a result is the template.
    Raw,
}

impl ChatTemplate {
    pub fn render(self, prompt: &Prompt) -> String {
        match self {
            ChatTemplate::ChatMl => format!(
                "<|im_start|>system\n{}<|im_end|>\n<|im_start|>user\n{}<|im_end|>\n<|im_start|>assistant\n",
                prompt.system, prompt.user
            ),
            ChatTemplate::Llama3 => format!(
                "<|begin_of_text|><|start_header_id|>system<|end_header_id|>\n\n{}<|eot_id|>\
                 <|start_header_id|>user<|end_header_id|>\n\n{}<|eot_id|>\
                 <|start_header_id|>assistant<|end_header_id|>\n\n",
                prompt.system, prompt.user
            ),
            ChatTemplate::Raw => prompt.flat(),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ChatTemplate::ChatMl => "chatml",
            ChatTemplate::Llama3 => "llama3",
            ChatTemplate::Raw => "raw",
        }
    }

    /// Parse the optional suffix of a `llama:<path>#<template>` spec.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "chatml" => Some(ChatTemplate::ChatMl),
            "llama3" => Some(ChatTemplate::Llama3),
            "raw" => Some(ChatTemplate::Raw),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LlamaConfig {
    pub model_path: PathBuf,
    pub n_ctx: u32,
    pub n_batch: u32,
    pub template: ChatTemplate,
    /// Layers to offload to a GPU. Zero by default: the claim this project makes is
    /// that local reasoning is affordable, and a number that only holds on a machine
    /// with a discrete GPU is a different claim.
    pub n_gpu_layers: u32,
}

impl LlamaConfig {
    /// Parse a spec argument: a path, optionally `#chatml` / `#llama3` / `#raw`.
    ///
    /// An unrecognised suffix leaves the default in place rather than erroring,
    /// because the failure mode of a typo here is a worse score, not a wrong one, and
    /// the resolved template is recorded in [`ModelRuntime::name`] where the audit
    /// trail will show what actually ran.
    pub fn new(arg: &str) -> Self {
        let (path, template) = match arg.split_once('#') {
            Some((p, t)) => (p.trim(), ChatTemplate::parse(t)),
            None => (arg.trim(), None),
        };
        LlamaConfig {
            model_path: PathBuf::from(path),
            n_ctx: DEFAULT_N_CTX,
            n_batch: DEFAULT_N_BATCH,
            template: template.unwrap_or(ChatTemplate::ChatMl),
            n_gpu_layers: 0,
        }
    }

    pub fn with_template(mut self, template: ChatTemplate) -> Self {
        self.template = template;
        self
    }

    pub fn with_n_ctx(mut self, n_ctx: u32) -> Self {
        self.n_ctx = n_ctx.max(MIN_N_CTX);
        self
    }

    pub fn with_gpu_layers(mut self, n: u32) -> Self {
        self.n_gpu_layers = n;
        self
    }
}

/// The process-wide llama.cpp backend.
///
/// The `Result` is cached, not only the success case: if init failed once it will
/// fail the same way again, and every worker should get the same clean error rather
/// than a retry that re-enters library init. The error is stored as a `String`
/// because the backend's own error type need not be `Clone`.
fn backend() -> Result<&'static LlamaBackend, RuntimeError> {
    static BACKEND: OnceLock<Result<LlamaBackend, String>> = OnceLock::new();
    match BACKEND.get_or_init(|| LlamaBackend::init().map_err(|e| e.to_string())) {
        Ok(b) => Ok(b),
        Err(e) => Err(RuntimeError::Unavailable(format!(
            "llama.cpp backend init failed: {e}"
        ))),
    }
}

/// A set of weights shared by every worker.
///
/// `&'static` by way of [`Box::leak`], and that is a decision rather than an
/// oversight. Each worker holds a `LlamaContext` that borrows its model, so a single
/// struct owning both is self-referential — expressible only with pinning tricks or a
/// crate like `ouroboros`, both of which add machinery to state something simpler
/// than they are: these weights load once and live until the process exits, which is
/// what `&'static` means. One allocation for the life of the process, not a leak that
/// grows.
///
/// The marker impls are here rather than assumed from the binding crate, because the
/// pool's factory closure must be `Send + Sync` and this value is captured by it. The
/// assertion being made is narrow and is the one llama.cpp's own multi-context server
/// makes: **a loaded model is immutable, and `&LlamaModel` is only ever used to read
/// weights and vocabulary, never to mutate.** All mutation lives in the per-worker
/// `LlamaContext`, which is never shared and never crosses a thread boundary. If the
/// binding already provides these impls, this wrapper is redundant but harmless.
#[derive(Clone, Copy)]
pub struct SharedModel(&'static LlamaModel);

// SAFETY: see the type's doc comment. Read-only access to immutable, fully-loaded
// weights; every mutable llama.cpp object in this module is thread-local to a worker.
unsafe impl Send for SharedModel {}
unsafe impl Sync for SharedModel {}

impl SharedModel {
    pub fn get(self) -> &'static LlamaModel {
        self.0
    }
}

/// Load the weights once, for the whole process.
///
/// Called from `scorer_from_spec` *before* any worker is spawned, so a missing model,
/// a wrong path, or an out-of-memory load is one clear error at startup rather than N
/// identical ones surfacing from inside threads.
pub fn load_shared(cfg: &LlamaConfig) -> Result<SharedModel, RuntimeError> {
    let backend = backend()?;
    check_model_file(&cfg.model_path)?;

    let params = LlamaModelParams::default().with_n_gpu_layers(cfg.n_gpu_layers);
    let model = LlamaModel::load_from_file(backend, &cfg.model_path, &params).map_err(|e| {
        RuntimeError::Unavailable(format!("could not load {}: {e}", cfg.model_path.display()))
    })?;
    Ok(SharedModel(Box::leak(Box::new(model))))
}

/// Checked before the path reaches the loader.
///
/// Not redundant. A missing file, a directory, and a zero-byte download all produce
/// the same opaque failure from the C++ side, and "no such model" versus "the
/// download was interrupted" are different things to tell an operator. Zero length is
/// called out specifically because it is what a killed `fetch-models.sh` leaves
/// behind.
fn check_model_file(path: &Path) -> Result<(), RuntimeError> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Err(RuntimeError::Unavailable(format!(
            "{} is a directory; the `llama:` spec wants the path to a .gguf file",
            path.display()
        ))),
        Ok(meta) if meta.len() == 0 => Err(RuntimeError::Unavailable(format!(
            "{} is empty — an interrupted download leaves exactly this",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) => Err(RuntimeError::Unavailable(format!(
            "cannot read {}: {e}",
            path.display()
        ))),
    }
}

/// One worker's inference state: shared weights, a private context.
pub struct LlamaRuntime {
    model: SharedModel,
    ctx: LlamaContext<'static>,
    template: ChatTemplate,
    label: String,
    n_ctx: usize,
    n_batch: usize,
}

impl LlamaRuntime {
    /// Construct on the worker thread that will use it.
    ///
    /// The context, not the model, is what makes this per-thread: it holds the KV
    /// cache that generation mutates.
    pub fn new(model: SharedModel, cfg: &LlamaConfig) -> Result<Self, RuntimeError> {
        let backend = backend()?;
        let n_ctx = cfg.n_ctx.max(MIN_N_CTX);
        let params = LlamaContextParams::default().with_n_ctx(NonZeroU32::new(n_ctx));
        let ctx = model.get().new_context(backend, params).map_err(|e| {
            RuntimeError::Unavailable(format!("could not create llama context: {e}"))
        })?;

        let label = match cfg.model_path.file_stem().and_then(|s| s.to_str()) {
            Some(stem) => stem.to_string(),
            // A path that is not valid UTF-8 is no reason to refuse to score, but the
            // audit trail still has to say something attributable.
            None => "gguf".to_string(),
        };

        Ok(LlamaRuntime {
            model,
            ctx,
            template: cfg.template,
            label,
            n_ctx: n_ctx as usize,
            n_batch: cfg.n_batch.max(64) as usize,
        })
    }
}

impl ModelRuntime for LlamaRuntime {
    fn name(&self) -> String {
        // Model identity and framing together, because a score produced under the
        // wrong chat template is a different measurement from one produced under the
        // right one, and the audit entry is the only place that distinction survives.
        format!("llama.cpp:{}:{}", self.label, self.template.as_str())
    }

    fn complete(&mut self, prompt: &Prompt, max_tokens: usize) -> Result<String, RuntimeError> {
        // Every call starts from an empty cache. Without this, decision N would be
        // conditioned on decisions 1..N-1 — which would make a node's score depend on
        // the order the harness happened to ingest records in, and destroy the
        // reproducibility the audit log claims.
        self.ctx.clear_kv_cache();

        let model = self.model.get();
        let text = self.template.render(prompt);
        let tokens = ffi::tokenize(model, &text)?;

        // `AddBos::Always` should make this impossible, so this is a guard against the
        // binding rather than against the model. It matters because it is the one place
        // in this crate where a bad value would not become a `RuntimeError`: the
        // sampling index below is `batch.n_tokens() - 1`, which on an empty batch is
        // `-1` passed into `candidates_ith` — out-of-range indexing on the C++ side, so
        // a panic or worse rather than an outcome. And this is the module the default
        // build never typechecks, which is precisely where an assumption about the
        // binding should be stated as a check.
        if tokens.is_empty() {
            return Err(RuntimeError::Backend(
                "tokenizer returned no tokens for a non-empty prompt".to_string(),
            ));
        }

        // Refused, not truncated. Cutting the tail of a prompt silently changes the
        // question — the neighbour list, which is the evidence, is at the end — and
        // then reports the answer to that different question as a score. The caller
        // turns this into `NeedsHumanReview` with the reason attached, which is a
        // usable signal; a quietly truncated prompt is not.
        if tokens.len() + max_tokens > self.n_ctx {
            return Err(RuntimeError::Backend(format!(
                "prompt is {} tokens with {max_tokens} reserved for the reply, over the \
                 {}-token window; not truncated, because cutting the neighbour list \
                 would change the question being asked",
                tokens.len(),
                self.n_ctx
            )));
        }

        // Bounded by `n_batch`, so the ingest below is a single decode. The prompt
        // builder caps its own output well under this; the check exists so that if
        // that ever stops being true the failure is a message rather than a silent
        // partial ingest.
        if tokens.len() > self.n_batch {
            return Err(RuntimeError::Backend(format!(
                "prompt is {} tokens, over the {}-token batch size",
                tokens.len(),
                self.n_batch
            )));
        }

        let mut batch = LlamaBatch::new(self.n_batch, 1);
        let last = tokens.len().saturating_sub(1);
        for (i, token) in tokens.iter().enumerate() {
            // Logits are wanted only at the final position; requesting them
            // everywhere allocates a vocab-sized row per token for no purpose.
            ffi::add(&mut batch, *token, i as i32, i == last)?;
        }
        ffi::decode(&mut self.ctx, &mut batch)?;

        let mut out = String::new();
        let mut n_cur = tokens.len() as i32;
        let eos = model.token_eos();

        for _ in 0..max_tokens {
            // Sampled from the last position that carried logits: the end of the
            // prompt on the first pass, the single appended token thereafter.
            let token = ffi::greedy(&mut self.ctx, batch.n_tokens() - 1);
            if token == eos {
                break;
            }
            match model.token_to_str(token, Special::Tokenize) {
                Ok(piece) => out.push_str(&piece),
                // A token that is not valid UTF-8 on its own is ordinary
                // mid-codepoint output. Skipping costs a character; failing the call
                // costs the decision.
                Err(_) => {}
            }

            // The reply is one JSON object. Once it closes, anything further is
            // commentary the parser would have to disambiguate, and generating it
            // spends the scarcest resource in the system on nothing.
            if closes_json(&out) {
                break;
            }

            batch.clear();
            ffi::add(&mut batch, token, n_cur, true)?;
            n_cur += 1;
            ffi::decode(&mut self.ctx, &mut batch)?;
        }

        if out.trim().is_empty() {
            return Err(RuntimeError::Empty);
        }
        Ok(out)
    }
}

/// Every call into `llama-cpp-2`, in one place.
///
/// Isolated deliberately. This is the module the default build does not typecheck, so
/// when the binding crate renames a method the repair should be four small functions
/// rather than a search through generation logic. Each one does nothing but call
/// through and map the error into [`RuntimeError`].
mod ffi {
    use super::*;

    pub fn tokenize(model: &LlamaModel, text: &str) -> Result<Vec<LlamaToken>, RuntimeError> {
        model
            .str_to_token(text, AddBos::Always)
            .map_err(|e| RuntimeError::Backend(format!("tokenization failed: {e}")))
    }

    pub fn add(
        batch: &mut LlamaBatch,
        token: LlamaToken,
        pos: i32,
        logits: bool,
    ) -> Result<(), RuntimeError> {
        batch
            .add(token, pos, &[0], logits)
            .map_err(|e| RuntimeError::Backend(format!("batch build failed at {pos}: {e}")))
    }

    pub fn decode(ctx: &mut LlamaContext<'static>, batch: &mut LlamaBatch) -> Result<(), RuntimeError> {
        ctx.decode(batch)
            .map_err(|e| RuntimeError::Backend(format!("decode failed: {e}")))
    }

    /// Argmax over the logits at `idx`.
    ///
    /// The two-statement form is load-bearing: `candidates_ith` borrows the context
    /// immutably and `sample_token_greedy` needs it mutably, so the candidate array
    /// has to be materialised — and the borrow ended — before sampling. Written as
    /// one expression this does not compile.
    pub fn greedy(ctx: &mut LlamaContext<'static>, idx: i32) -> LlamaToken {
        let candidates = llama_cpp_2::token::data_array::LlamaTokenDataArray::from_iter(
            ctx.candidates_ith(idx),
            false,
        );
        ctx.sample_token_greedy(candidates)
    }
}

/// Has a balanced top-level JSON object appeared yet?
///
/// String- and escape-aware, so a `}` inside the rationale does not stop generation
/// partway through the object — which would turn every well-explained answer into a
/// parse failure and leave only the terse ones.
fn closes_json(s: &str) -> bool {
    let mut depth = 0usize;
    let mut opened = false;
    let mut in_string = false;
    let mut escaped = false;
    // Byte-wise is safe here: the four ASCII bytes matched below cannot appear inside
    // a multi-byte UTF-8 sequence, whose continuation bytes are all >= 0x80.
    for &c in s.as_bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            continue;
        }
        match c {
            b'"' => in_string = true,
            b'{' => {
                depth += 1;
                opened = true;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                if opened && depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_model_is_a_specific_error_not_an_opaque_one() {
        match check_model_file(Path::new("models/definitely-not-here.gguf")) {
            Err(RuntimeError::Unavailable(why)) => assert!(why.contains("cannot read"), "{why}"),
            other => panic!("expected Unavailable: {other:?}"),
        }
    }

    #[test]
    fn a_directory_is_distinguished_from_a_missing_file() {
        match check_model_file(Path::new(".")) {
            Err(RuntimeError::Unavailable(why)) => assert!(why.contains("directory"), "{why}"),
            other => panic!("expected Unavailable: {other:?}"),
        }
    }

    #[test]
    fn json_close_detection_survives_braces_in_strings() {
        assert!(!closes_json(r#"{"fraud_score": 0.5"#));
        assert!(!closes_json(r#"{"rationale": "set {a,b}"#));
        assert!(closes_json(r#"{"rationale": "set {a,b} overlaps"}"#));
        assert!(closes_json(r#"{"a": {"b": 1}} trailing"#));
        // An escaped quote must not read as closing the string.
        assert!(closes_json(r#"{"r": "he said \"}\" once"}"#));
        // An em-dash mid-rationale must not confuse the byte scan.
        assert!(closes_json(r#"{"r": "three devices — one card"}"#));
    }

    #[test]
    fn the_chatml_framing_marks_the_assistant_turn() {
        let p = Prompt {
            system: "S".to_string(),
            user: "U".to_string(),
        };
        let rendered = ChatTemplate::ChatMl.render(&p);
        assert!(rendered.ends_with("<|im_start|>assistant\n"), "{rendered}");
        assert!(ChatTemplate::Raw.render(&p).contains('S'));
    }

    #[test]
    fn a_spec_can_name_its_template_and_a_typo_falls_back_visibly() {
        let cfg = LlamaConfig::new("models/qwen.gguf#llama3");
        assert_eq!(cfg.template, ChatTemplate::Llama3);
        assert_eq!(cfg.model_path, PathBuf::from("models/qwen.gguf"));

        // Unrecognised: default template, and `name()` will record which one ran.
        let cfg = LlamaConfig::new("models/qwen.gguf#alpaca");
        assert_eq!(cfg.template, ChatTemplate::ChatMl);

        let cfg = LlamaConfig::new("  models/qwen.gguf  ");
        assert_eq!(cfg.model_path, PathBuf::from("models/qwen.gguf"));
    }
}
