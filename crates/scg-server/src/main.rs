//! `scg-server` — HTTP and websocket access to a live graph.
//!
//! ```text
//! cargo run -p scg-server
//! cargo run -p scg-server -- --scenario sharded_ring
//! cargo run -p scg-server -- --scorer stub
//! cargo run -p scg-server --features llama -- --scorer llama:models/qwen2.5-3b-instruct-q4_k_m.gguf
//! ```
//!
//! This binary is the demonstration surface. It is not the measurement surface — no
//! endpoint here reports precision or recall, and the numbers that go in front of
//! anyone come from `cargo run --release -p scg-eval`, against a held-out split, at a
//! threshold chosen on tuning data. Keeping those in separate binaries is the cheapest
//! available guarantee that a demo figure never gets quoted as a result.
//!
//! ## Timing differs from both other configurations, on purpose
//!
//! `EngineConfig::default()` runs the epistemic sweep every 30 seconds, which is right
//! for a long-lived process and useless in front of an audience — the twin-rings
//! scenario would appear to do nothing at all. `EngineConfig::for_eval()` runs it every
//! 250ms, which is right for a harness driving ingest faster than wall-clock. The
//! server sits between them and prints what it chose at startup. What the sweep *does*
//! is identical in all three; only how often it fires changes.

mod api;
mod scenarios;
mod state;
mod ws;

use clap::Parser;
use scenarios::Scenario;
use scg_core::{AlwaysReviewScorer, EngineConfig, RuleScorer, Scorer};
use state::{AppState, ScorerBuilder};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tower_http::cors::{Any, CorsLayer};

#[derive(Parser, Debug)]
#[command(
    name = "scg-server",
    about = "Serve a live SCG graph over HTTP and websocket. Demonstration only; measurements come from scg-eval."
)]
struct Args {
    /// Address to listen on. Must be `ip:port` — a hostname is rejected so that
    /// whether the socket is loopback is decidable before it is bound.
    #[arg(long, default_value = "127.0.0.1:8080")]
    bind: String,

    /// Scoring backend.
    ///
    /// - `rules` — the deterministic scorer.
    /// - `always-review` — every call degrades. The failure path, everywhere at once.
    /// - `stub` — the inference pool with no model behind it. Labelled `no-model`.
    /// - `malformed` — a backend whose every reply is unparseable.
    /// - `llama:<path.gguf>[#chatml|#llama3|#raw]` — needs `--features llama`.
    /// - `api:<base-url>` — needs `--features api`.
    #[arg(long, default_value = "rules")]
    scorer: String,

    /// Inference worker threads. Ignored by `rules` and `always-review`.
    ///
    /// Bounded by memory rather than cores: each worker holds its own model context.
    #[arg(long, default_value_t = scg_inference::DEFAULT_WORKERS)]
    workers: usize,

    /// Plant a scenario at startup, so the graph is not empty on first load.
    #[arg(long)]
    scenario: Option<String>,

    /// How often the epistemic reorganizer sweeps, in seconds.
    ///
    /// Five rather than the 30-second production default, because an implicit edge
    /// that appears half a minute after the graph settles reads as nothing happening.
    /// This changes when the sweep runs, not what it concludes.
    #[arg(long, default_value_t = 5)]
    epistemic_interval_secs: u64,

    /// How often the metabolic sweep ticks, in seconds.
    #[arg(long, default_value_t = 5)]
    metabolism_tick_secs: u64,

    /// Shorten metabolism's half-life so decay is visible in a demo rather than
    /// two minutes after everyone has stopped watching.
    #[arg(long)]
    fast_decay: bool,

    /// Turn off the epistemic reorganizer, to show what the observed graph alone
    /// concluded.
    #[arg(long)]
    no_epistemic: bool,

    /// Turn off metabolism entirely — no decay, no pruning.
    #[arg(long)]
    no_metabolism: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                // A malformed `RUST_LOG` falls back to a default instead of taking
                // the process down before it has logged anything that would explain
                // why.
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,scg_server=debug")),
        )
        .init();

    let addr: SocketAddr = args.bind.parse().map_err(|e| {
        anyhow::anyhow!(
            "--bind {:?} is not an ip:port address: {e}\n\
             try 127.0.0.1:8080, or 0.0.0.0:8080 to accept connections from the network",
            args.bind
        )
    })?;

    if !addr.ip().is_loopback() {
        // Said once, plainly, rather than mitigated with an auth layer nobody
        // verifies. There is no authentication on this server and `/api/ingest`
        // accepts arbitrary graph data.
        tracing::warn!(
            "binding to {addr}, which is not loopback. This server has no \
             authentication and its ingest endpoint accepts any graph data offered. \
             It is a demonstration surface, not a service."
        );
    }

    let cfg = build_engine_config(&args);
    let spec = args.scorer.clone();
    let build = scorer_builder(args.workers);

    // A bad `--scorer` fails here, before the socket is bound, so the process either
    // starts serving a working graph or exits with the reason.
    let st = AppState::new(cfg.clone(), spec.clone(), build)?;

    {
        let sess = st.session().await;
        tracing::info!("scorer: {} (spec {spec})", sess.scorer_name);
    }
    tracing::info!(
        "epistemic sweep every {}s ({}), metabolism tick every {}s ({}), half-life {}s",
        cfg.epistemic.interval.as_secs(),
        if cfg.epistemic.enabled { "on" } else { "off" },
        cfg.metabolism.tick.as_secs(),
        if cfg.metabolism.enabled { "on" } else { "off" },
        cfg.metabolism.half_life.as_secs(),
    );

    if let Some(name) = &args.scenario {
        let sc = Scenario::parse(name).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown scenario {name:?}\nvalid: {}",
                Scenario::ALL
                    .into_iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        let outcome = st.run_scenario(sc).await?;
        tracing::info!(
            "planted {}: {} nodes, {} edges, {} signals; settled={} in {}ms (peak {} in flight)",
            sc.as_str(),
            outcome.planted.nodes,
            outcome.planted.edges,
            outcome.planted.signals,
            outcome.settled,
            outcome.settle_ms,
            outcome.peak_in_flight,
        );
        if !outcome.settled {
            tracing::warn!(
                "the graph had not stopped reacting when the scenario returned; \
                 {} messages were still in flight",
                outcome.residual_in_flight
            );
        }
    }

    // Permissive CORS, deliberately and only because there is nothing to protect: the
    // server holds no credentials, sets no cookies, and by default listens on
    // loopback. An origin allowlist here would restrict which page can reach a port
    // that any local process can already open a socket to, which is theatre. The
    // actual boundary is the bind address, and a non-loopback bind warns above.
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let app = api::router()
        .merge(ws::router())
        .layer(cors)
        .with_state(st.clone());

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| anyhow::anyhow!("cannot bind {addr}: {e}"))?;

    tracing::info!("listening on http://{addr}");
    tracing::info!("  GET  http://{addr}/api/health");
    tracing::info!("  GET  http://{addr}/api/graph");
    tracing::info!("  GET  ws://{addr}/ws");
    tracing::info!("dashboard: cd frontend && npm install && npm run dev");

    let served = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    // Stop the sweeps and ask every node to exit before the process leaves. Nothing
    // is persisted — this is a single-process in-memory system and process death is
    // data loss by design — so this is about exiting cleanly, not about durability.
    tracing::info!("shutting down the graph");
    st.session().await.engine.stop().await;

    served.map_err(|e| anyhow::anyhow!("server error: {e}"))
}

async fn shutdown_signal() {
    // A failed handler registration would mean the process cannot be stopped with
    // ctrl-c, which is worth one line of log rather than a panic on startup.
    match tokio::signal::ctrl_c().await {
        Ok(()) => tracing::info!("ctrl-c received"),
        Err(e) => tracing::error!("cannot listen for ctrl-c ({e}); shutdown will not be graceful"),
    }
}

fn build_engine_config(args: &Args) -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.epistemic.enabled = !args.no_epistemic;
    cfg.epistemic.interval = Duration::from_secs(args.epistemic_interval_secs.max(1));
    cfg.metabolism.enabled = !args.no_metabolism;
    cfg.metabolism.tick = Duration::from_secs(args.metabolism_tick_secs.max(1));
    if args.fast_decay {
        // Compressed timescale, same mechanism. `prune_requires_peak` is left alone:
        // it is the condition that stops metabolism from garbage-collecting the whole
        // graph, and relaxing it to make pruning more visible would be demonstrating
        // a bug.
        cfg.metabolism.half_life = Duration::from_secs(10);
        cfg.metabolism.grace = Duration::from_secs(5);
        cfg.metabolism.prune_idle = Duration::from_secs(20);
    }
    cfg
}

/// Resolve a `--scorer` spec.
///
/// Near-identical to `scg-eval`'s. Not shared, because the direction of the dependency
/// matters more than the four duplicated lines: the measurement binary must not depend
/// on the demonstration binary, or "the harness" stops being a thing that can be
/// audited on its own. The model backends *are* shared —
/// `scg_inference::scorer_from_spec` owns the `#[cfg]` ladder — so the part where a
/// divergence could actually change a score has exactly one implementation.
fn scorer_builder(workers: usize) -> ScorerBuilder {
    Arc::new(move |spec: &str| -> anyhow::Result<Arc<dyn Scorer>> {
        match spec {
            "rules" => Ok(Arc::new(RuleScorer::new())),
            "always-review" => Ok(Arc::new(AlwaysReviewScorer::new(
                "server: scorer backend deliberately unavailable",
            ))),
            other => scg_inference::scorer_from_spec(other, workers).map_err(|e| {
                anyhow::anyhow!(
                    "could not build scorer `{other}`: {e}\n\
                     available: rules, always-review, stub, malformed, \
                     llama:<path.gguf>[#chatml|#llama3|#raw], api:<base-url>"
                )
            }),
        }
    })
}
