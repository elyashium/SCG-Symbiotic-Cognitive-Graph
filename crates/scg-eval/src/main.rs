//! `scg-eval` — the only place SCG's numbers come from.
//!
//! ```text
//! cargo run --release -p scg-eval
//! cargo run --release -p scg-eval -- --dark-ring-rate 0.5     # what the corroboration bound costs
//! cargo run --release -p scg-eval -- --scorer always-review   # the degradation path, end to end
//! ```
//!
//! Release mode matters: the metabolic sweep and the brute-force vector index are
//! hot loops, and a debug build's timings are not measurements of anything.
//!
//! The flow is fixed and deliberately boring:
//!
//! 1. generate a seeded dataset of independent cohorts
//! 2. split it on whole cohorts — never on nodes, which would cut rings in half
//! 3. run the tuning split, pick a flag threshold from it
//! 4. run the held-out split *once*, at that threshold
//! 5. report, including everything that would undermine the report
//!
//! Step 4 happens once. There is no path in this binary that re-picks a threshold
//! after seeing held-out results, and `metrics::select_threshold` only accepts a
//! `TuningSplit`, so there is no path that could be added by accident either.

mod dataset;
mod harness;
mod metrics;
mod report;

use anyhow::Context;
use clap::Parser;
use dataset::{flatten, Dataset, GenConfig};
use scg_core::{AlwaysReviewScorer, EngineConfig, RuleScorer, Scorer};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "scg-eval",
    about = "Generate a labeled synthetic graph, run SCG against it, and report measured precision/recall on a held-out split."
)]
struct Args {
    /// Dataset seed. The same seed reproduces the same graph on any platform.
    #[arg(long, default_value_t = 20260830)]
    seed: u64,

    /// Independent sub-populations. Splitting happens on these.
    #[arg(long, default_value_t = 30)]
    cohorts: usize,

    #[arg(long, default_value_t = 5)]
    rings_per_cohort: usize,

    #[arg(long, default_value_t = 3)]
    innocents_per_cohort: usize,

    #[arg(long, default_value_t = 15)]
    background_users: usize,

    /// Fraction of rings planted with no chargeback anywhere. These cannot clear
    /// the corroboration bound, so raising this measures what the bound costs in
    /// recall — a number worth publishing rather than a confound to avoid.
    #[arg(long, default_value_t = 0.0)]
    dark_ring_rate: f64,

    /// Fraction of legitimate shared-infrastructure groups where a member has a
    /// genuine dispute. Lowering this inflates precision for free; it is exposed
    /// as a flag so that anyone can check the figure was not obtained that way.
    #[arg(long, default_value_t = 0.35)]
    innocent_chargeback_rate: f64,

    #[arg(long, default_value_t = 0.12)]
    background_chargeback_rate: f64,

    #[arg(long, default_value_t = 0.20)]
    holdout_fraction: f64,

    /// Fix the flag threshold instead of selecting it on the tuning split.
    /// Rejected if it sits at or below `UNCORROBORATED_CEILING`.
    #[arg(long)]
    threshold: Option<f32>,

    /// Which scorer to measure.
    ///
    /// - `rules` — the deterministic scorer.
    /// - `always-review` — returns `NeedsHumanReview` for every call, exercising
    ///   the graceful degradation path across a whole dataset rather than in one
    ///   unit test.
    /// - `stub` — the inference pool with no model behind it. Measures the
    ///   plumbing, and is labelled `no-model` in the report so it can never be
    ///   mistaken for a model result.
    /// - `malformed` — an inference backend whose every reply is unusable.
    /// - `llama:<path.gguf>[#chatml|#llama3|#raw]` — needs `--features llama`.
    /// - `api:<base-url>` — needs `--features api`.
    #[arg(long, default_value = "rules")]
    scorer: String,

    /// Inference worker threads. Ignored by `rules` and `always-review`.
    ///
    /// Bounded by memory, not cores: each worker holds its own model context. Two
    /// is the default because a third rarely adds throughput on a laptop and does
    /// add a gigabyte.
    #[arg(long, default_value_t = 2)]
    workers: usize,

    /// Run a held-out decay window after the evidence cascade and report metrics
    /// before and after it. Threshold tuning stays on baseline metabolism.
    #[arg(long)]
    metabolism_stress: bool,

    /// Turn off the epistemic reorganizer, to separate what it contributes from
    /// what the observed graph already contained.
    #[arg(long)]
    no_epistemic: bool,

    /// Override the per-node scoring ceiling. Raise it if the report warns that
    /// the ceiling is capping recall.
    #[arg(long)]
    max_diagnoses: Option<u32>,

    /// Write the full report as JSON, including every ring and false alarm.
    #[arg(long)]
    json: Option<PathBuf>,

    /// Write the rendered text report here as well as to stdout.
    #[arg(long)]
    out: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let gen_cfg = GenConfig {
        seed: args.seed,
        cohorts: args.cohorts.max(2),
        rings_per_cohort: args.rings_per_cohort,
        innocents_per_cohort: args.innocents_per_cohort,
        background_users_per_cohort: args.background_users,
        dark_ring_rate: args.dark_ring_rate,
        innocent_chargeback_rate: args.innocent_chargeback_rate,
        background_chargeback_rate: args.background_chargeback_rate,
        holdout_fraction: args.holdout_fraction,
    };

    let data = Dataset::generate(gen_cfg.clone());
    let (tuning, heldout) = data.split();

    eprintln!(
        "generated {} nodes across {} cohorts: {} rings, {} innocent groups",
        data.node_count(),
        data.cohorts.len(),
        data.ring_count(),
        data.innocent_count()
    );
    eprintln!(
        "split: {} tuning cohorts, {} held-out cohorts",
        tuning.cohorts().len(),
        heldout.cohorts().len()
    );

    // Threshold selection must run without compressed decay. Otherwise its score
    // depends on replay duration as well as the flag threshold.
    let tuning_engine_cfg = build_engine_config(&args, false);
    let engine_cfg = build_engine_config(&args, args.metabolism_stress);
    let scorer = build_scorer(&args.scorer, args.workers)?;
    let scorer_name = scorer.name();

    // --- tuning run ---
    eprintln!("running tuning split ({})...", scorer_name);
    let (t_links, t_signals, _) = flatten(tuning.cohorts());
    let tuning_run = harness::run_split(
        &t_links,
        &t_signals,
        tuning_engine_cfg.clone(),
        scorer.clone(),
        // No audit log needed for a threshold sweep, and pulling one per node
        // would dominate the runtime for no benefit.
        false,
        Duration::ZERO,
    )
    .await;

    let choice = match args.threshold {
        Some(t) => {
            let t = metrics::validate_threshold(t)?;
            metrics::ThresholdChoice {
                threshold: t,
                tuning_f1: None,
                sweep: Vec::new(),
            }
        }
        None => metrics::select_threshold(&tuning, &tuning_run),
    };
    eprintln!(
        "flag threshold {:.2} (tuning F1 {:?})",
        choice.threshold, choice.tuning_f1
    );

    // --- held-out run: once, at the chosen threshold ---
    eprintln!("running held-out split...");
    let (h_links, h_signals, _) = flatten(heldout.cohorts());
    let heldout_run = harness::run_split(
        &h_links,
        &h_signals,
        engine_cfg.clone(),
        scorer.clone(),
        // The audit log is what lets the report state a cause for each miss
        // instead of speculating about one.
        true,
        if args.metabolism_stress {
            Duration::from_secs(2)
        } else {
            Duration::ZERO
        },
    )
    .await;

    let (heldout_nodes, unlabeled) =
        metrics::node_metrics(heldout.cohorts(), &heldout_run, choice.threshold);
    let heldout_rings = metrics::ring_metrics(heldout.cohorts(), &heldout_run, choice.threshold);
    let (tuning_nodes, _) = metrics::node_metrics(tuning.cohorts(), &tuning_run, choice.threshold);
    let pre_metabolism_metrics = heldout_run
        .pre_metabolism_snapshots
        .as_ref()
        .map(|snapshots| {
            let mut before_run = heldout_run.clone();
            before_run.snapshots = snapshots.clone();
            (
                metrics::node_metrics(heldout.cohorts(), &before_run, choice.threshold).0,
                metrics::ring_metrics(heldout.cohorts(), &before_run, choice.threshold),
            )
        });
    let (heldout_pre_metabolism_nodes, heldout_pre_metabolism_rings) =
        pre_metabolism_metrics.map_or((None, None), |(nodes, rings)| (Some(nodes), Some(rings)));

    let rep = report::EvalReport {
        scorer: scorer_name,
        dataset: gen_cfg,
        engine: engine_cfg,
        tuning_engine: tuning_engine_cfg,
        metabolism_stress: args.metabolism_stress,
        heldout_pre_metabolism_nodes,
        heldout_pre_metabolism_rings,
        tuning_shape: metrics::split_shape(tuning.cohorts()),
        heldout_shape: metrics::split_shape(heldout.cohorts()),
        threshold: choice,
        tuning_nodes,
        heldout_nodes,
        heldout_rings,
        tuning_run: (&tuning_run).into(),
        heldout_run: (&heldout_run).into(),
        unlabeled_nodes: unlabeled,
    };

    let text = report::render(&rep);
    println!("{text}");

    if let Some(path) = &args.out {
        std::fs::write(path, &text)
            .with_context(|| format!("writing report to {}", path.display()))?;
    }
    if let Some(path) = &args.json {
        let json = serde_json::to_string_pretty(&rep).context("serializing report")?;
        std::fs::write(path, json)
            .with_context(|| format!("writing json to {}", path.display()))?;
    }

    // A graph that never settled invalidates every number above, so it must not
    // exit 0. A harness that reports unusable results as success is how a bad
    // number ends up on a slide.
    if !rep.tuning_run.settled || !rep.heldout_run.settled {
        anyhow::bail!(
            "the graph did not reach a standstill before measurement; the report \
             above is not valid"
        );
    }
    if args.metabolism_stress
        && rep
            .heldout_run
            .metabolism
            .as_ref()
            .is_none_or(|m| m.decayed_nodes == 0)
    {
        anyhow::bail!(
            "--metabolism-stress completed without measurable confidence decay on held-out nodes"
        );
    }
    Ok(())
}

fn build_engine_config(args: &Args, metabolism_stress: bool) -> EngineConfig {
    let mut cfg = EngineConfig::for_eval();
    if let Some(n) = args.max_diagnoses {
        cfg.max_diagnoses_per_node = n;
    }
    cfg.epistemic.enabled = !args.no_epistemic;
    if metabolism_stress {
        // Fast enough to fire several times inside a run, so the recall cost of
        // forgetting is actually exercised rather than asserted. Everything else
        // about metabolism is left alone — the point is to measure the real
        // mechanism at a compressed timescale, not a different mechanism.
        cfg.metabolism.tick = Duration::from_millis(250);
        cfg.metabolism.half_life = Duration::from_millis(300);
        cfg.metabolism.grace = Duration::from_millis(50);
        cfg.metabolism.prune_idle = Duration::from_millis(1_000);
    }
    cfg
}

/// Resolve the `--scorer` flag.
///
/// Both families run through this one function, and that is the point of the
/// comparison in the report: a rule score and a model score are produced by the same
/// harness, over the same dataset, at a threshold chosen the same way. There is no
/// second code path for the model side that could have been tuned differently.
///
/// Model specs are delegated to `scg_inference::scorer_from_spec` rather than
/// reimplemented here, so a backend the binary was not compiled with produces one
/// clear error in one place instead of silently becoming the stub.
fn build_scorer(spec: &str, workers: usize) -> anyhow::Result<Arc<dyn Scorer>> {
    match spec {
        "rules" => Ok(Arc::new(RuleScorer::new())),
        "always-review" => Ok(Arc::new(AlwaysReviewScorer::new(
            "eval: scorer backend deliberately unavailable",
        ))),
        other => scg_inference::scorer_from_spec(other, workers).map_err(|e| {
            anyhow::anyhow!(
                "could not build scorer `{other}`: {e}\n\
                 available: rules, always-review, stub, malformed, \
                 llama:<path.gguf>[#chatml|#llama3|#raw], api:<base-url>"
            )
        }),
    }
}
