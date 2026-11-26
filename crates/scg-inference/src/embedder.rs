//! Getting a vector out of a model server without occupying the async executor.
//!
//! [`crate::ollama::OllamaEmbedder`] is blocking: it writes a request to a socket and
//! then sits in `read` until the server answers. That is the same hazard as token
//! generation and for the same reason — a future that blocks inside `poll` *occupies* a
//! runtime thread rather than yielding it — so it gets the same treatment: a small fixed
//! pool of `std::thread` workers, a bounded queue, and an async caller parked on a
//! channel. See [`crate::pool`] for the long version of why `tokio::spawn` and
//! `spawn_blocking` are both wrong here.
//!
//! ## What this pool does that the scoring pool does not
//!
//! Three things, all of them about the fact that a vector is *stored* whereas a score is
//! consumed and forgotten:
//!
//! - **Width is probed once at construction and enforced on every response.**
//!   [`scg_core::TextEmbedder::dim`] is synchronous and infallible, so the width has to
//!   be known before the first chunk is embedded. It cannot be looked up in a table of
//!   model names, because that table is wrong the moment someone pulls a model that is
//!   not in it — and wrong here is silent: [`scg_core::cosine_similarity`] returns `0.0`
//!   on a width mismatch, so a mis-widthed corpus is an index that looks populated and
//!   matches nothing.
//! - **Vectors are L2-normalized.** `nomic-embed-text` does not return unit vectors, and
//!   [`scg_core::memory::centroid`] takes a plain mean. Mixing magnitudes there means the
//!   chunk that happened to come back longest dictates the direction of the whole node's
//!   centroid, which decides where every subsequent chunk is placed.
//! - **Degenerate vectors are refused rather than stored.** A zero vector, a NaN, or an
//!   infinity all survive JSON parsing and all destroy comparison downstream in ways that
//!   look like "nothing is similar" rather than like an error.
//!
//! ## Why there is no `shutdown`
//!
//! [`crate::pool::BlockingPool::shutdown`] exists to guarantee that gigabyte-scale model
//! contexts are dropped. A worker here holds a parsed URL and a model name. Dropping the
//! [`PooledEmbedder`] closes the queue, every worker's `blocking_recv` returns `None`, and
//! they exit — so there is nothing a join would prove, and adding one would mean either a
//! blocking call on the async side or interior mutability protecting handles nobody reads.

use crate::runtime::RuntimeError;
use scg_core::embed::{Embedding, TextEmbedder};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::oneshot;

/// Default embedding workers.
///
/// Two, matching the scoring pool, but for a different reason: Ollama serialises
/// embedding requests per model, so a third worker would queue inside the server instead
/// of here — where the queue is bounded, measured, and sheds rather than growing.
pub const DEFAULT_EMBED_WORKERS: usize = 2;

/// Queue slots per worker.
///
/// Deeper than the scoring pool's four. A scoring job that waits long enough is abandoned
/// by the node that asked, so depth past a certain point converts shed load into wasted
/// predictions. Ingestion is the opposite shape: one document arrives as forty chunks at
/// once, an embedding takes tens of milliseconds rather than seconds, and nothing gives up
/// early — so the burst fits and shedding it would drop text.
pub const EMBED_QUEUE_PER_WORKER: usize = 8;

/// Ceiling on workers, so a flag cannot oversubscribe a server that answers serially.
pub const MAX_EMBED_WORKERS: usize = 8;

/// A vector width below this is not a mistake worth guessing around.
///
/// Sixteen floats cannot separate a corpus: everything scores near everything, placement
/// collapses to one node, and retrieval returns whatever was ingested first. Seen in
/// practice when an endpoint answers with an error object that happens to contain a short
/// numeric array.
const MIN_PLAUSIBLE_DIM: usize = 16;

/// A blocking text-to-vector backend.
///
/// Separate from [`TextEmbedder`] on purpose: this is the synchronous shape that runs on
/// a worker thread, and it is a trait rather than a concrete type so the pool itself can
/// be tested — queue behaviour, the width guard, the degenerate-vector guard — without a
/// model server anywhere in the loop. Those are exactly the paths that are hard to
/// reproduce on demand against a real server.
pub trait BlockingEmbed: Send + Sync + 'static {
    /// Host and model. Recorded next to the corpus, so a set of stored vectors can be
    /// attributed to the thing that produced them.
    fn name(&self) -> String;

    /// Embed one string. Blocking; called only from a worker thread.
    fn embed_blocking(&self, text: &str) -> Result<Vec<f32>, RuntimeError>;
}

impl BlockingEmbed for crate::ollama::OllamaEmbedder {
    fn name(&self) -> String {
        crate::ollama::OllamaEmbedder::name(self)
    }

    fn embed_blocking(&self, text: &str) -> Result<Vec<f32>, RuntimeError> {
        self.embed(text)
    }
}

struct Job {
    text: String,
    reply: oneshot::Sender<Result<Vec<f32>, RuntimeError>>,
    enqueued: Instant,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct EmbedStats {
    pub submitted: u64,
    /// Refused because the queue was full. Not an error — it is the ceiling working —
    /// but every one of these is a chunk that was not stored, so ingestion has to
    /// report them rather than log them.
    pub shed: u64,
    /// Picked up and found abandoned, because the caller had gone away.
    pub abandoned: u64,
    pub completed: u64,
    /// The backend answered with an error.
    pub failed: u64,
    /// The backend answered with a vector of the wrong width. Counted separately from
    /// `failed` because it means something changed underneath a live corpus — a model
    /// swapped, or a second server behind the same URL — and the fix is not a retry.
    pub width_mismatches: u64,
    /// The backend answered with a vector that cannot be compared: all zeros, a NaN, or
    /// an infinity.
    pub degenerate: u64,
    pub total_queue_wait_ms: u64,
    pub total_embed_ms: u64,
}

impl EmbedStats {
    pub fn mean_queue_wait_ms(&self) -> Option<f64> {
        let n = self.completed + self.failed;
        (n > 0).then(|| self.total_queue_wait_ms as f64 / n as f64)
    }

    pub fn mean_embed_ms(&self) -> Option<f64> {
        let n = self.completed + self.failed;
        (n > 0).then(|| self.total_embed_ms as f64 / n as f64)
    }

    /// Vectors that reached a caller. `completed` counts what the backend returned;
    /// this counts what survived the guards.
    pub fn usable(&self) -> u64 {
        self.completed
            .saturating_sub(self.width_mismatches)
            .saturating_sub(self.degenerate)
    }
}

#[derive(Default)]
struct Counters {
    submitted: AtomicU64,
    shed: AtomicU64,
    abandoned: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    width_mismatches: AtomicU64,
    degenerate: AtomicU64,
    queue_wait_ms: AtomicU64,
    embed_ms: AtomicU64,
}

/// A [`TextEmbedder`] that runs a blocking backend on dedicated OS threads.
pub struct PooledEmbedder {
    jobs: mpsc::Sender<Job>,
    /// Kept only so a dead worker can be distinguished from a busy one on the shed path.
    /// Never joined; see the module docs.
    workers: Vec<std::thread::JoinHandle<()>>,
    name: String,
    dim: usize,
    queue_depth: usize,
    counters: Arc<Counters>,
}

impl PooledEmbedder {
    /// Start the pool, probing the backend for its width first.
    ///
    /// The probe happens here, on the calling thread, before any worker exists — so an
    /// unreachable server or an unpulled model is one error at startup naming the fix,
    /// rather than one `Unavailable` per chunk of a document that then appears to have
    /// been ingested. It is also the only place the width can be learned: `dim()` is
    /// infallible by the time anything calls it, and it has to be right.
    pub fn start(backend: Arc<dyn BlockingEmbed>, workers: usize) -> Result<Self, RuntimeError> {
        let workers = workers.clamp(1, MAX_EMBED_WORKERS);
        let queue_depth = workers * EMBED_QUEUE_PER_WORKER;
        let name = backend.name();

        let probe = backend.embed_blocking("dimension probe")?;
        let dim = probe.len();
        if dim < MIN_PLAUSIBLE_DIM {
            return Err(RuntimeError::Unavailable(format!(
                "{name} answered a probe with {dim} floats, which is too few to be an \
                 embedding model; check that the model name is an embedding model \
                 (e.g. `nomic-embed-text`) and not a chat model"
            )));
        }

        let (tx, rx) = mpsc::channel::<Job>(queue_depth);
        let rx = Arc::new(Mutex::new(rx));
        let counters = Arc::new(Counters::default());

        let mut handles = Vec::with_capacity(workers);
        for index in 0..workers {
            let rx = Arc::clone(&rx);
            let backend = Arc::clone(&backend);
            let counters = Arc::clone(&counters);
            let handle = std::thread::Builder::new()
                .name(format!("scg-embed-{index}"))
                .spawn(move || worker_loop(index, rx, &*backend, &counters));
            match handle {
                Ok(h) => handles.push(h),
                // Unlike the scoring pool there is nothing to unwind: no worker holds a
                // model, so the threads that did start are simply a smaller pool. Only a
                // pool of zero is a failure.
                Err(e) if handles.is_empty() => {
                    return Err(RuntimeError::Unavailable(format!(
                        "could not spawn an embedding worker: {e}"
                    )))
                }
                Err(e) => {
                    tracing::warn!(
                        worker = index,
                        error = %e,
                        started = handles.len(),
                        "could not spawn every embedding worker; continuing with fewer"
                    );
                    break;
                }
            }
        }

        Ok(PooledEmbedder {
            jobs: tx,
            workers: handles,
            name,
            dim,
            queue_depth,
            counters,
        })
    }

    pub fn workers(&self) -> usize {
        self.workers.len()
    }

    pub fn queue_depth(&self) -> usize {
        self.queue_depth
    }

    pub fn stats(&self) -> EmbedStats {
        EmbedStats {
            submitted: self.counters.submitted.load(Ordering::Relaxed),
            shed: self.counters.shed.load(Ordering::Relaxed),
            abandoned: self.counters.abandoned.load(Ordering::Relaxed),
            completed: self.counters.completed.load(Ordering::Relaxed),
            failed: self.counters.failed.load(Ordering::Relaxed),
            width_mismatches: self.counters.width_mismatches.load(Ordering::Relaxed),
            degenerate: self.counters.degenerate.load(Ordering::Relaxed),
            total_queue_wait_ms: self.counters.queue_wait_ms.load(Ordering::Relaxed),
            total_embed_ms: self.counters.embed_ms.load(Ordering::Relaxed),
        }
    }

    /// Enqueue or shed. Synchronous, so nothing blocks a runtime thread.
    fn submit(
        &self,
        text: &str,
    ) -> Result<oneshot::Receiver<Result<Vec<f32>, RuntimeError>>, String> {
        let (reply, rx) = oneshot::channel();
        let job = Job {
            text: text.to_string(),
            reply,
            enqueued: Instant::now(),
        };
        self.counters.submitted.fetch_add(1, Ordering::Relaxed);
        match self.jobs.try_send(job) {
            Ok(()) => Ok(rx),
            Err(TrySendError::Full(_)) => {
                self.counters.shed.fetch_add(1, Ordering::Relaxed);
                // Distinguished here rather than reported as plain overload. A queue that
                // is full because every worker died looks identical from the caller's
                // side, and the two have nothing in common: one clears on its own, the
                // other never does.
                let live = self.workers.iter().filter(|h| !h.is_finished()).count();
                Err(if live == 0 {
                    format!("every {} embedding worker has exited", self.workers.len())
                } else {
                    format!(
                        "embedding queue is full ({} waiting, {live} workers busy)",
                        self.queue_depth
                    )
                })
            }
            Err(TrySendError::Closed(_)) => Err("the embedding pool is shutting down".to_string()),
        }
    }

    /// Apply the guards that make a returned vector safe to store.
    fn accept(&self, v: Vec<f32>) -> Embedding {
        if v.len() != self.dim {
            self.counters
                .width_mismatches
                .fetch_add(1, Ordering::Relaxed);
            return Embedding::unavailable(format!(
                "{} returned {} floats but this corpus is {} wide; a stored vector of the \
                 wrong width compares equal to nothing, so it is refused rather than \
                 written. Did the model behind this endpoint change?",
                self.name,
                v.len(),
                self.dim
            ));
        }
        let mut norm = 0.0f32;
        for x in &v {
            if !x.is_finite() {
                self.counters.degenerate.fetch_add(1, Ordering::Relaxed);
                return Embedding::unavailable(format!(
                    "{} returned a vector containing a non-finite value; it would make \
                     every comparison against it meaningless",
                    self.name
                ));
            }
            norm += x * x;
        }
        let norm = norm.sqrt();
        if !norm.is_finite() || norm <= f32::EPSILON {
            self.counters.degenerate.fetch_add(1, Ordering::Relaxed);
            return Embedding::unavailable(format!(
                "{} returned a zero-length vector, which has no direction to compare",
                self.name
            ));
        }
        // Normalized here rather than left to the consumer, because there is a consumer
        // that cannot do it: `memory::centroid` takes a plain mean, so an unnormalized
        // vector votes in proportion to its magnitude.
        Embedding::Vector(v.into_iter().map(|x| x / norm).collect())
    }

    async fn one(&self, rx: oneshot::Receiver<Result<Vec<f32>, RuntimeError>>) -> Embedding {
        match rx.await {
            Ok(Ok(v)) => self.accept(v),
            Ok(Err(e)) => Embedding::unavailable(format!("{}: {e}", self.name)),
            // The worker exited between accepting the job and answering.
            Err(_) => Embedding::unavailable(format!(
                "{} accepted the request and never answered; the embedding worker is gone",
                self.name
            )),
        }
    }
}

#[async_trait::async_trait]
impl TextEmbedder for PooledEmbedder {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed(&self, text: &str) -> Embedding {
        if text.trim().is_empty() {
            // Not sent. Servers disagree about whether this is a 400 or a zero vector,
            // and one of those two answers is storable and useless.
            return Embedding::unavailable("nothing to embed: the text is empty or whitespace");
        }
        match self.submit(text) {
            Ok(rx) => self.one(rx).await,
            Err(why) => Embedding::unavailable(why),
        }
    }

    /// Submit a window, then await it — so `workers` requests are in flight at once.
    ///
    /// The default implementation awaits each embedding before submitting the next, which
    /// idles every worker but one and makes a forty-chunk document forty round trips
    /// long. The window is the queue depth, so a batch fills the queue exactly rather
    /// than overflowing it and shedding its own tail.
    async fn embed_batch(&self, texts: &[String]) -> Vec<Embedding> {
        let mut out = Vec::with_capacity(texts.len());
        for window in texts.chunks(self.queue_depth.max(1)) {
            // Two passes rather than one: every submit happens before any await, which is
            // the entire point. Interleaving them is the sequential version with extra
            // steps.
            let mut pending = Vec::with_capacity(window.len());
            for text in window {
                if text.trim().is_empty() {
                    pending.push(Err(Embedding::unavailable(
                        "nothing to embed: the text is empty or whitespace",
                    )));
                    continue;
                }
                pending.push(match self.submit(text) {
                    Ok(rx) => Ok(rx),
                    Err(why) => Err(Embedding::unavailable(why)),
                });
            }
            for slot in pending {
                out.push(match slot {
                    Ok(rx) => self.one(rx).await,
                    Err(e) => e,
                });
            }
        }
        out
    }
}

fn worker_loop(
    index: usize,
    rx: Arc<Mutex<mpsc::Receiver<Job>>>,
    backend: &dyn BlockingEmbed,
    counters: &Counters,
) {
    loop {
        // Scoped so the guard is released before the request goes out; holding it across
        // the call would serialise the pool into one worker while looking like a pool.
        // `blocking_recv` is safe here for the same reason as in `pool::worker_loop`:
        // this is a `std::thread`, so there is no tokio context to panic about.
        let job = {
            let mut guard = match rx.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.blocking_recv()
        };
        let Some(job) = job else {
            return;
        };

        let waited = job.enqueued.elapsed();
        counters
            .queue_wait_ms
            .fetch_add(millis(waited), Ordering::Relaxed);

        if job.reply.is_closed() {
            counters.abandoned.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                worker = index,
                waited_ms = millis(waited),
                "dropping abandoned embedding job"
            );
            continue;
        }

        let started = Instant::now();
        let result = backend.embed_blocking(&job.text);
        counters
            .embed_ms
            .fetch_add(millis(started.elapsed()), Ordering::Relaxed);
        match &result {
            Ok(_) => counters.completed.fetch_add(1, Ordering::Relaxed),
            Err(e) => {
                tracing::warn!(worker = index, error = %e, "embedding failed");
                counters.failed.fetch_add(1, Ordering::Relaxed)
            }
        };

        let _ = job.reply.send(result);
    }
}

fn millis(d: Duration) -> u64 {
    d.as_millis().min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A backend that answers from a script. No socket, no server.
    struct Fake {
        /// What to return, cycling if there are fewer entries than calls.
        script: Vec<Result<Vec<f32>, RuntimeError>>,
        calls: AtomicUsize,
        /// Held before answering, so a test can fill the queue deterministically.
        delay: Duration,
    }

    impl Fake {
        fn always(v: Vec<f32>) -> Arc<Fake> {
            Arc::new(Fake {
                script: vec![Ok(v)],
                calls: AtomicUsize::new(0),
                delay: Duration::ZERO,
            })
        }

        fn scripted(script: Vec<Result<Vec<f32>, RuntimeError>>) -> Arc<Fake> {
            Arc::new(Fake {
                script,
                calls: AtomicUsize::new(0),
                delay: Duration::ZERO,
            })
        }

        fn slow(v: Vec<f32>, delay: Duration) -> Arc<Fake> {
            Arc::new(Fake {
                script: vec![Ok(v)],
                calls: AtomicUsize::new(0),
                delay,
            })
        }
    }

    impl BlockingEmbed for Fake {
        fn name(&self) -> String {
            "fake".to_string()
        }

        fn embed_blocking(&self, _text: &str) -> Result<Vec<f32>, RuntimeError> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            match self.script.get(n % self.script.len().max(1)) {
                Some(scripted) => scripted.clone(),
                None => Err(RuntimeError::Empty),
            }
        }
    }

    fn wide(dim: usize, seed: f32) -> Vec<f32> {
        (0..dim).map(|i| seed + i as f32 * 0.01).collect()
    }

    #[test]
    fn the_width_is_probed_before_any_chunk_is_embedded() {
        // Not read from a table of model names, which would be wrong the moment someone
        // pulls a model that is not in it.
        let pool = PooledEmbedder::start(Fake::always(wide(64, 1.0)), 1).expect("pool");
        assert_eq!(pool.dim(), 64);
        assert_eq!(pool.name(), "fake");
    }

    #[test]
    fn a_backend_that_cannot_be_reached_fails_at_startup_not_per_chunk() {
        // One error naming the fix, rather than a document that appears ingested and is
        // forty `Unavailable`s.
        let err = PooledEmbedder::start(
            Fake::scripted(vec![Err(RuntimeError::Backend(
                "connection refused".into(),
            ))]),
            2,
        )
        .err();
        match err {
            Some(RuntimeError::Backend(why)) => {
                assert!(why.contains("connection refused"), "{why}")
            }
            other => panic!("expected a Backend error: {other:?}"),
        }
    }

    #[test]
    fn a_chat_model_behind_an_embeddings_url_is_refused_by_name() {
        // Four floats parse fine and are catastrophic: everything scores near everything.
        let err = PooledEmbedder::start(Fake::always(vec![0.1, 0.2, 0.3, 0.4]), 1).err();
        match err {
            Some(RuntimeError::Unavailable(why)) => {
                assert!(why.contains("too few"), "{why}");
                assert!(why.contains("nomic-embed-text"), "{why}");
            }
            other => panic!("expected Unavailable: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_returned_vector_is_unit_length() {
        // Matches `HashingEmbedder`, and it has to: `memory::centroid` takes a plain
        // mean, so an unnormalized vector votes in proportion to its magnitude.
        let pool = PooledEmbedder::start(Fake::always(wide(32, 5.0)), 1).expect("pool");
        let v = pool
            .embed("anything")
            .await
            .into_vector()
            .expect("a vector");
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "norm was {norm}");
    }

    #[tokio::test]
    async fn a_width_that_changes_under_a_live_corpus_is_refused_and_counted() {
        // The probe answers 32; the next call answers 16. Storing that would be a chunk
        // that matches nothing while looking placed.
        let pool = PooledEmbedder::start(
            Fake::scripted(vec![Ok(wide(32, 1.0)), Ok(wide(16, 1.0))]),
            1,
        )
        .expect("pool");
        let out = pool.embed("anything").await;
        let reason = out.reason().unwrap_or_default().to_string();
        assert!(reason.contains("16 floats"), "{reason}");
        assert!(reason.contains("32 wide"), "{reason}");
        assert_eq!(pool.stats().width_mismatches, 1);
        assert_eq!(pool.stats().usable(), 0);
    }

    #[tokio::test]
    async fn a_nan_never_reaches_storage() {
        let mut poisoned = wide(32, 1.0);
        if let Some(slot) = poisoned.get_mut(7) {
            *slot = f32::NAN;
        }
        let pool = PooledEmbedder::start(Fake::scripted(vec![Ok(wide(32, 1.0)), Ok(poisoned)]), 1)
            .expect("pool");
        let out = pool.embed("anything").await;
        assert!(
            out.reason().unwrap_or_default().contains("non-finite"),
            "{:?}",
            out.reason()
        );
        assert_eq!(pool.stats().degenerate, 1);
    }

    #[tokio::test]
    async fn a_zero_vector_is_refused_rather_than_normalized_into_nonsense() {
        // Dividing by a zero norm yields NaNs; storing them yields an index that answers
        // nothing and reports no error.
        let pool = PooledEmbedder::start(
            Fake::scripted(vec![Ok(wide(32, 1.0)), Ok(vec![0.0; 32])]),
            1,
        )
        .expect("pool");
        let out = pool.embed("anything").await;
        assert!(
            out.reason().unwrap_or_default().contains("zero-length"),
            "{:?}",
            out.reason()
        );
    }

    #[tokio::test]
    async fn empty_text_is_never_sent() {
        let fake = Fake::always(wide(32, 1.0));
        let pool =
            PooledEmbedder::start(Arc::clone(&fake) as Arc<dyn BlockingEmbed>, 1).expect("pool");
        let before = fake.calls.load(Ordering::SeqCst);
        assert!(pool.embed("   \n\t ").await.vector().is_none());
        assert_eq!(fake.calls.load(Ordering::SeqCst), before);
        assert_eq!(pool.stats().submitted, 0);
    }

    #[tokio::test]
    async fn a_backend_error_becomes_a_reason_not_a_panic() {
        let pool = PooledEmbedder::start(
            Fake::scripted(vec![
                Ok(wide(32, 1.0)),
                Err(RuntimeError::Backend("HTTP 404: model not found".into())),
            ]),
            1,
        )
        .expect("pool");
        let out = pool.embed("anything").await;
        let reason = out.reason().unwrap_or_default().to_string();
        assert!(reason.contains("model not found"), "{reason}");
        assert_eq!(pool.stats().failed, 1);
    }

    #[tokio::test]
    async fn a_batch_holds_the_queue_open_rather_than_shedding_its_own_tail() {
        // Three times the queue depth through a slow backend. The windowing is what makes
        // this pass: submitting all of them at once would shed everything past the queue.
        let pool = PooledEmbedder::start(Fake::slow(wide(32, 1.0), Duration::from_millis(2)), 2)
            .expect("pool");
        let texts: Vec<String> = (0..pool.queue_depth() * 3)
            .map(|i| format!("chunk {i}"))
            .collect();
        let out = pool.embed_batch(&texts).await;
        assert_eq!(out.len(), texts.len());
        assert!(
            out.iter().all(|e| e.vector().is_some()),
            "{:?}",
            pool.stats()
        );
        assert_eq!(pool.stats().shed, 0, "{:?}", pool.stats());
    }

    #[tokio::test]
    async fn a_batch_matches_one_at_a_time() {
        let pool = PooledEmbedder::start(Fake::always(wide(32, 3.0)), 2).expect("pool");
        let texts = vec!["alpha".to_string(), "beta".to_string()];
        let batched = pool.embed_batch(&texts).await;
        let single = vec![pool.embed("alpha").await, pool.embed("beta").await];
        assert_eq!(batched, single);
    }

    #[tokio::test]
    async fn an_empty_entry_in_a_batch_does_not_shift_the_others() {
        // Position is load-bearing: `scg-ingest` zips the results back against its
        // chunks, so an entry that is dropped rather than refused would attach every
        // subsequent vector to the wrong paragraph.
        let pool = PooledEmbedder::start(Fake::always(wide(32, 1.0)), 1).expect("pool");
        let texts = vec!["alpha".to_string(), "  ".to_string(), "gamma".to_string()];
        let out = pool.embed_batch(&texts).await;
        assert_eq!(out.len(), 3);
        assert!(out[0].vector().is_some());
        assert!(out[1].vector().is_none());
        assert!(out[2].vector().is_some());
    }
}
