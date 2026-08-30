//! The blocking worker pool.
//!
//! This is the crate's load-bearing piece, and the reason it exists at all.
//!
//! ## Why `std::thread`, not `tokio::spawn`
//!
//! `tokio::spawn` schedules a future onto the runtime's worker threads. A future
//! that blocks for two seconds inside `poll` does not yield — it *occupies* one of
//! those threads for two seconds. With four runtime workers and five nodes
//! reasoning at once, the executor stops making progress on everything else,
//! including the message passing every node depends on to make progress at all.
//! The graph appears to deadlock, and the cause is invisible in a flamegraph
//! because nothing is spinning.
//!
//! `tokio::task::spawn_blocking` is the usual answer, and it would work, but its
//! pool grows to 512 threads by default. Handing a CPU-bound model an unbounded
//! thread count is how you get a machine that thrashes rather than one that queues.
//! A small fixed pool with a bounded queue makes the resource ceiling explicit:
//! `workers` predictions run at once, `queue_depth` wait, everything else is shed
//! immediately as [`RuntimeError::Overloaded`] rather than queued behind work that
//! will time out anyway.
//!
//! ## The async boundary
//!
//! [`BlockingPool::submit`] is synchronous and returns a `oneshot::Receiver`. The
//! awaiting tokio task is *parked on a channel*, not blocking a runtime thread, so
//! the executor stays free to run every other node while one waits. That is the
//! whole trick, and it is why the node-side timeout in `scg-core` can be honoured
//! at all.

use crate::prompt::Prompt;
use crate::runtime::{ModelRuntime, RuntimeError, RuntimeFactory};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::oneshot;

/// Sane ceiling on workers.
///
/// Each worker holds its own model context, and for a quantised 3B model that is
/// roughly a gigabyte of KV cache and weights-adjacent allocation apiece. Past a
/// few workers the machine is memory-bound, not compute-bound, and adding threads
/// makes every prediction slower rather than adding throughput.
pub const MAX_WORKERS: usize = 8;

struct Job {
    prompt: Prompt,
    max_tokens: usize,
    reply: oneshot::Sender<Result<String, RuntimeError>>,
    enqueued: Instant,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct PoolStats {
    pub submitted: u64,
    /// Jobs refused because the queue was full. A non-zero value here is not an
    /// error, it is the load ceiling doing its job — but it does mean some nodes
    /// escalated for capacity reasons rather than evidential ones, which the eval
    /// report has to separate out or the precision figure is measuring the wrong
    /// thing.
    pub shed: u64,
    /// Jobs a worker picked up and found already abandoned, because the awaiting
    /// node had timed out. Counted because it is the clearest signal that
    /// `inference_timeout` is set below what the backend can actually deliver.
    pub abandoned: u64,
    pub completed: u64,
    pub failed: u64,
    pub total_queue_wait_ms: u64,
    pub total_generate_ms: u64,
}

impl PoolStats {
    pub fn mean_queue_wait_ms(&self) -> Option<f64> {
        let n = self.completed + self.failed;
        (n > 0).then(|| self.total_queue_wait_ms as f64 / n as f64)
    }

    pub fn mean_generate_ms(&self) -> Option<f64> {
        let n = self.completed + self.failed;
        (n > 0).then(|| self.total_generate_ms as f64 / n as f64)
    }
}

#[derive(Default)]
struct Counters {
    submitted: AtomicU64,
    shed: AtomicU64,
    abandoned: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    queue_wait_ms: AtomicU64,
    generate_ms: AtomicU64,
}

pub struct BlockingPool {
    /// A tokio channel rather than `std::sync::mpsc::sync_channel`, for one
    /// specific reason: `Scorer` requires `Send + Sync`, so every field reachable
    /// from a shared `&ModelScorer` has to be `Sync`. `tokio::sync::mpsc::Sender`
    /// is unambiguously both, and its `try_send` gives exactly the shed-on-full
    /// behaviour a bounded queue needs. The receiving end is bridged back to
    /// blocking threads with `blocking_recv`.
    jobs: mpsc::Sender<Job>,
    /// Kept so `shutdown` can join the workers and know the model contexts were
    /// actually dropped. A GGUF context holds a large mapping; leaking it in a
    /// long-running server is a slow memory leak that looks like a plateau.
    workers: Vec<std::thread::JoinHandle<()>>,
    backend: String,
    queue_depth: usize,
    counters: Arc<Counters>,
}

impl BlockingPool {
    /// Start `workers` threads, each with its own runtime.
    ///
    /// Fails if *any* worker's runtime fails to construct. Reporting that here,
    /// synchronously, is the point: a caller can then fall back to a different
    /// scorer before a single node has been given a bogus answer. The alternative —
    /// letting workers die quietly and turning every later job into a timeout —
    /// produces a graph that looks like it is thinking and is not.
    pub fn start(
        workers: usize,
        queue_depth: usize,
        factory: RuntimeFactory,
    ) -> Result<Self, RuntimeError> {
        let workers = workers.clamp(1, MAX_WORKERS);
        let queue_depth = queue_depth.max(1);

        let (tx, rx) = mpsc::channel::<Job>(queue_depth);
        let rx = Arc::new(Mutex::new(rx));
        let factory = Arc::new(factory);
        let counters = Arc::new(Counters::default());

        // Each worker reports whether its runtime loaded before any job is
        // accepted, so `start` can return a real error instead of a pool that is
        // silently dead.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<String, RuntimeError>>();

        let mut handles = Vec::with_capacity(workers);
        // Collected rather than returned immediately, so that a spawn failure
        // halfway through leaves by the same cleanup path as a load failure —
        // draining the queue and joining the workers that did start. Two exits that
        // both have to remember to free gigabytes of model weights is one exit too
        // many.
        let mut first_error: Option<RuntimeError> = None;
        for index in 0..workers {
            let rx = Arc::clone(&rx);
            let factory = Arc::clone(&factory);
            let counters = Arc::clone(&counters);
            let ready_tx = ready_tx.clone();
            let handle = std::thread::Builder::new()
                .name(format!("scg-infer-{index}"))
                .spawn(move || {
                    // Constructed *on this thread*. A llama.cpp context is bound to
                    // whatever thread allocated it in practice, and loading here also
                    // means N workers load in parallel rather than serially.
                    let mut runtime = match factory(index) {
                        Ok(r) => {
                            let _ = ready_tx.send(Ok(r.name()));
                            r
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    drop(ready_tx);
                    worker_loop(index, rx, &mut *runtime, &counters);
                });
            match handle {
                Ok(h) => handles.push(h),
                Err(e) => {
                    first_error = Some(RuntimeError::Unavailable(format!(
                        "could not spawn inference worker {index}: {e}"
                    )));
                    break;
                }
            }
        }
        // Dropped so the loop below terminates once every worker has reported.
        drop(ready_tx);

        let mut backend = String::new();
        // Exactly one readiness message per worker that was actually spawned.
        for _ in 0..handles.len() {
            match ready_rx.recv() {
                Ok(Ok(name)) => {
                    if backend.is_empty() {
                        backend = name;
                    }
                }
                Ok(Err(e)) => {
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
                // A worker panicked before reporting. Treated as a load failure
                // rather than ignored, because the pool would otherwise run one
                // worker short with nothing anywhere saying so.
                Err(_) => {
                    if first_error.is_none() {
                        first_error = Some(RuntimeError::Unavailable(
                            "an inference worker exited before reporting readiness".to_string(),
                        ));
                    }
                }
            }
        }

        if let Some(e) = first_error {
            // Close the queue so any worker that *did* start unwinds and drops its
            // model, then wait for it. Returning early with threads still holding
            // gigabytes of weights is how a fallback path ends up out of memory.
            drop(tx);
            for h in handles {
                let _ = h.join();
            }
            return Err(e);
        }

        Ok(BlockingPool {
            jobs: tx,
            workers: handles,
            backend,
            queue_depth,
            counters,
        })
    }

    /// Convenience constructor for a pool of identical stub runtimes.
    pub fn stub(workers: usize) -> Result<Self, RuntimeError> {
        Self::start(
            workers,
            workers * 4,
            Box::new(|_| Ok(Box::new(crate::runtime::StubRuntime::new()))),
        )
    }

    pub fn backend(&self) -> &str {
        &self.backend
    }

    pub fn queue_depth(&self) -> usize {
        self.queue_depth
    }

    pub fn workers(&self) -> usize {
        self.workers.len()
    }

    /// Hand a prompt to the pool.
    ///
    /// Synchronous and non-blocking: it either enqueues or sheds. The returned
    /// receiver is what the async caller awaits, which is what keeps the executor
    /// free while a prediction runs.
    pub fn submit(
        &self,
        prompt: Prompt,
        max_tokens: usize,
    ) -> Result<oneshot::Receiver<Result<String, RuntimeError>>, RuntimeError> {
        let (reply, rx) = oneshot::channel();
        let job = Job {
            prompt,
            max_tokens,
            reply,
            enqueued: Instant::now(),
        };
        self.counters.submitted.fetch_add(1, Ordering::Relaxed);
        match self.jobs.try_send(job) {
            Ok(()) => Ok(rx),
            Err(TrySendError::Full(_)) => {
                self.counters.shed.fetch_add(1, Ordering::Relaxed);
                Err(RuntimeError::Overloaded {
                    queued: self.queue_depth,
                })
            }
            Err(TrySendError::Closed(_)) => Err(RuntimeError::ShuttingDown),
        }
    }

    pub fn stats(&self) -> PoolStats {
        PoolStats {
            submitted: self.counters.submitted.load(Ordering::Relaxed),
            shed: self.counters.shed.load(Ordering::Relaxed),
            abandoned: self.counters.abandoned.load(Ordering::Relaxed),
            completed: self.counters.completed.load(Ordering::Relaxed),
            failed: self.counters.failed.load(Ordering::Relaxed),
            total_queue_wait_ms: self.counters.queue_wait_ms.load(Ordering::Relaxed),
            total_generate_ms: self.counters.generate_ms.load(Ordering::Relaxed),
        }
    }

    /// Close the queue and wait for every worker to finish its current job.
    ///
    /// Blocking, so callers on the async side should reach it through
    /// `spawn_blocking` or from `main` after the runtime has stopped. It cannot
    /// interrupt a prediction already in progress: llama.cpp offers no cancellation
    /// point, so the honest bound on shutdown latency is one generation.
    pub fn shutdown(self) {
        drop(self.jobs);
        for h in self.workers {
            let _ = h.join();
        }
    }
}

fn worker_loop(
    index: usize,
    rx: Arc<Mutex<mpsc::Receiver<Job>>>,
    runtime: &mut dyn ModelRuntime,
    counters: &Counters,
) {
    loop {
        // Scoped so the guard is released *before* the prediction runs. Holding it
        // across `complete` would serialise the pool into a single worker while
        // looking, in the code, exactly like a pool.
        //
        // The guard *is* held across the receive, which is intentional and harmless:
        // one worker at a time waits at the queue, takes a job, releases the lock,
        // and starts predicting, at which point the next worker moves into the
        // waiting position. All N can be mid-prediction simultaneously; only the
        // hand-off is serialised, and that costs nothing next to a generation.
        //
        // `blocking_recv` panics if a tokio runtime context is present on the
        // calling thread. There is none here: these are `std::thread` workers, and
        // tokio's context is thread-local, so a freshly spawned OS thread never
        // inherits one. Moving this loop onto `tokio::spawn` would both reintroduce
        // the executor-starvation problem this crate exists to avoid *and* turn that
        // note into a panic.
        let job = {
            let mut guard = match rx.lock() {
                Ok(g) => g,
                // A poisoned lock means another worker panicked while holding it.
                // The receiver has no invariant a panic could half-apply, so
                // recovering is strictly better than taking the remaining workers
                // down with it.
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.blocking_recv()
        };
        let Some(job) = job else {
            // Sender dropped and the queue is drained: the pool is shutting down.
            return;
        };

        let waited = job.enqueued.elapsed();
        counters
            .queue_wait_ms
            .fetch_add(millis(waited), Ordering::Relaxed);

        // The node that asked has already given up — its `inference_timeout` fired
        // and the receiver is gone. Running the prediction anyway would spend the
        // scarcest resource in the system on an answer nobody can read, and under
        // load that is self-perpetuating: every job is stale by the time it is
        // picked up.
        if job.reply.is_closed() {
            counters.abandoned.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                worker = index,
                waited_ms = millis(waited),
                "dropping abandoned inference job"
            );
            continue;
        }

        let started = Instant::now();
        let result = runtime.complete(&job.prompt, job.max_tokens);
        counters
            .generate_ms
            .fetch_add(millis(started.elapsed()), Ordering::Relaxed);
        match &result {
            Ok(_) => counters.completed.fetch_add(1, Ordering::Relaxed),
            Err(e) => {
                tracing::warn!(worker = index, error = %e, "inference failed");
                counters.failed.fetch_add(1, Ordering::Relaxed)
            }
        };

        // Send failure means the receiver went away between the check above and
        // here. Nothing to do about it and nothing lost: the node has already
        // recorded a timeout.
        let _ = job.reply.send(result);
    }
}

fn millis(d: Duration) -> u64 {
    // `as_millis` is u128. Saturating rather than wrapping, so a pathological
    // duration shows up as an implausibly large number instead of a small one.
    d.as_millis().min(u64::MAX as u128) as u64
}
