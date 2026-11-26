//! `scg` — a shell over a live graph.
//!
//! ```text
//! cargo run -p scg-cli
//! cargo run -p scg-cli -- --ingest docs --ask "what is the refund window?"
//! cargo run -p scg-cli -- --reasoner ollama:qwen2.5:3b --embedder ollama
//! ```
//!
//! This is the runtime the rest of the workspace is a library for. It starts an
//! [`Engine`], hands it an ingestion path, and gives you a prompt: file documents into
//! the graph, ask questions that spawn bounded agents, deliver hard signals and watch
//! the fraud half react, and read any node's decision trail.
//!
//! ## What it is not
//!
//! It is not the measurement surface. Nothing here prints precision or recall, because
//! a number produced by a shell session is a number produced against whatever happened
//! to be typed into it. Those come from `cargo run --release -p scg-eval`, against a
//! held-out split. Keeping the two binaries apart is the cheapest guarantee that a
//! figure from a demo never gets quoted as a result.
//!
//! ## Defaults run with nothing installed
//!
//! `--scorer rules`, `--reasoner extractive`, `--embedder hash`: no model server, no
//! network, no C++ toolchain. Every part of the architecture is exercised — chunking,
//! placement, retrieval, the agent loop, the audit trail — with the generative step
//! replaced by quoting the retrieved text and labelling it as quoted.
//!
//! Point `--reasoner` and `--embedder` at a local model server (`ollama`, or any
//! `http://host:port/base`) and the same paths run with a small language model in them.
//! That backend is plain HTTP over `std::net` and is compiled in unconditionally; it is
//! a runtime flag, not a cargo feature, because there is nothing to gate.

mod command;
mod exec;

use std::io::{IsTerminal, Write};
use std::sync::Arc;

use clap::Parser;
use scg_core::{AlwaysReviewScorer, Engine, EngineConfig, RuleScorer, Scorer};
use scg_ingest::ChunkConfig;

use command::{parse, Command};
use exec::Session;

#[derive(Parser, Debug)]
#[command(
    name = "scg",
    about = "Interactive shell over a live SCG graph. Ingest documents, ask questions, deliver signals, read audit trails."
)]
struct Args {
    /// Fraud scoring backend.
    ///
    /// - `rules` — the deterministic scorer. No model.
    /// - `always-review` — every call degrades, for exercising the failure path.
    /// - `ollama[:<model>]` / `http://<host>:<port>/<base>` — a local model server.
    /// - `stub`, `malformed` — plumbing and the unparseable-output fixture.
    /// - `llama:<path.gguf>` needs `--features llama`; `api:<url>` needs `--features api`.
    #[arg(long, default_value = "rules")]
    scorer: String,

    /// Reasoning backend for `ask`.
    ///
    /// `extractive` (the default) quotes the retrieved text, ranked and attributed, and
    /// labels it as not generated — so the agent loop is runnable with no model at all.
    /// `review` routes everything to review. Anything else is a model spec, as `--scorer`.
    #[arg(long, default_value = "extractive")]
    reasoner: String,

    /// Embedding backend. `hash` is in-process feature hashing; `ollama[:<model>]` and
    /// `http://<host>:<port>/<route>[#<model>]` use a model server.
    ///
    /// A corpus belongs to its embedder: vectors from two of these are not comparable,
    /// and the mismatch is reported as *dissimilarity* rather than as an error. Changing
    /// this flag against a graph that already holds chunks silently retires them.
    #[arg(long, default_value = "hash")]
    embedder: String,

    /// Inference worker threads. Ignored by the backends that have no pool.
    ///
    /// Bounded by memory rather than cores: each worker holds its own model context.
    #[arg(long, default_value_t = scg_inference::DEFAULT_WORKERS)]
    workers: usize,

    /// Ingest a file or directory before the prompt appears. Repeatable.
    #[arg(long = "ingest", value_name = "PATH")]
    ingest: Vec<String>,

    /// Ask a question before the prompt appears. Repeatable, and answered in order.
    #[arg(long = "ask", value_name = "QUESTION")]
    ask: Vec<String>,

    /// Stay at the prompt after `--ingest` and `--ask` have run.
    ///
    /// Implied when neither was given, so a bare `scg` is a shell and
    /// `scg --ask "…"` is a one-shot.
    #[arg(short, long)]
    interactive: bool,

    /// Chunk size, in characters. Chunks are split on paragraph boundaries where
    /// possible, and the report says which boundary each split actually landed on.
    #[arg(long, default_value_t = scg_ingest::DEFAULT_TARGET_CHARS)]
    target_chars: usize,

    /// Characters repeated from the end of one chunk at the start of the next, so a
    /// sentence spanning a boundary is whole in one of them.
    #[arg(long, default_value_t = scg_ingest::DEFAULT_OVERLAP_CHARS)]
    overlap_chars: usize,

    /// How often the epistemic reorganizer sweeps, in seconds.
    ///
    /// Five rather than the 30-second production default: an implicit edge that appears
    /// half a minute after you typed the command reads as nothing having happened. This
    /// changes when the sweep runs, not what it concludes.
    #[arg(long, default_value_t = 5)]
    epistemic_interval_secs: u64,

    /// How often the metabolic sweep ticks, in seconds.
    #[arg(long, default_value_t = 10)]
    metabolism_tick_secs: u64,

    /// Turn off the epistemic reorganizer, to see what the observed graph alone
    /// concluded.
    #[arg(long)]
    no_epistemic: bool,

    /// Turn off metabolism — no decay, no pruning. Useful when reading a graph slowly:
    /// otherwise an idle node's confidence has decayed by the time you inspect it.
    #[arg(long)]
    no_metabolism: bool,

    /// Turn off the agent supervisor. `search` still works; `ask` reports that it is off.
    #[arg(long)]
    no_agents: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                // Quiet by default, because this binary's output *is* its output — a
                // log line interleaved into a table is noise. `RUST_LOG=debug` for the
                // engine's own account of what it did.
                //
                // A malformed `RUST_LOG` falls back rather than taking the process down
                // before it has logged anything that would explain why.
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cfg = build_config(&args);

    // Every backend is built before the engine starts, so a bad spec is one error here
    // rather than one refusal per chunk of a document that then looks ingested.
    let scorer = build_scorer(&args.scorer, args.workers)?;
    let reasoner =
        scg_inference::reasoner_from_spec(&args.reasoner, args.workers).map_err(|e| {
            anyhow::anyhow!(
                "could not build reasoner `{}`: {e}\n\
             available: extractive, review, ollama[:<model>], http://<host>:<port>/<base>, \
             stub, malformed",
                args.reasoner
            )
        })?;
    // This one reaches the network before returning: an unreachable server or an
    // unpulled model is an error at startup, and it is where the vector width is
    // learned. That has to happen before the first write — a corpus half of one width
    // and half of another is not a corpus, and the symptom is silence.
    let embedder =
        scg_inference::embedder_from_spec(&args.embedder, args.workers).map_err(|e| {
            anyhow::anyhow!(
                "could not build embedder `{}`: {e}\n\
             available: hash[:<dim>], ollama[:<model>], http://<host>:<port>/<route>[#<model>]",
                args.embedder
            )
        })?;

    let scorer_name = exec::scorer_label(&args.scorer, &scorer);

    let engine = Engine::start_with(cfg, scorer, reasoner, embedder);
    // Taken back off the engine rather than off the values above: these are the names
    // the agent supervisor will actually attribute answers to, so if the two ever
    // disagreed, this is the one that is true.
    let reasoner_name = engine.agents().reasoner_name();
    let embedder_name = engine.agents().embedder_name();

    let chunking = ChunkConfig {
        target_chars: args.target_chars,
        overlap_chars: args.overlap_chars,
        ..ChunkConfig::default()
    };
    let ingest = exec::ingestor_for(&engine, chunking);

    let dim = ingest.dim();
    let mut session = Session::new(engine, ingest, scorer_name.clone());

    let tty = std::io::stdin().is_terminal();
    let one_shot = !args.ingest.is_empty() || !args.ask.is_empty();
    let interactive = args.interactive || !one_shot;

    if tty || !one_shot {
        println!(
            "scg — scorer {scorer_name}, reasoner {reasoner_name}, embedder {embedder_name} \
             ({dim} floats)"
        );
        if args.reasoner.trim().is_empty() || matches!(args.reasoner.trim(), "extractive" | "none")
        {
            // Said plainly and once. An extractive answer is quoted source text, and
            // reading it as a model's answer is the single most likely way to
            // misjudge what this run demonstrated.
            println!(
                "  the reasoner is extractive: answers are quoted from the retrieved \
                 text, not generated.\n  `--reasoner ollama:<model>` puts a small \
                 language model in that step."
            );
        }
        println!("  `help` for commands, `quit` to exit");
    }

    // `--ingest` before `--ask`, always, whatever order they were given in: asking a
    // question of a corpus that has not been filed yet gets an honest "nothing stored
    // matches that", which is a confusing way to learn about argument ordering.
    let mut ok = true;
    for path in &args.ingest {
        echo(tty, &format!("ingest {path}"));
        if !session
            .run(Command::Ingest {
                path: path.clone(),
                name: None,
            })
            .await?
        {
            ok = false;
            break;
        }
    }
    if ok {
        for question in &args.ask {
            echo(tty, &format!("ask {question}"));
            if !session
                .run(Command::Ask {
                    question: question.clone(),
                })
                .await?
            {
                break;
            }
        }
    }

    if interactive {
        repl(&mut session, tty).await?;
    }

    // The engine owns background tasks and a pool of worker threads. Stopping it is
    // what makes `quit` return promptly instead of waiting on a sweep that is asleep.
    session.engine.stop().await;
    Ok(())
}

/// Read commands until EOF or `quit`.
///
/// EOF exits, so `scg < script.txt` and `echo 'stats' | scg` both work — the shell is
/// scriptable without a second code path that would drift from this one.
async fn repl(session: &mut Session, tty: bool) -> anyhow::Result<()> {
    use tokio::io::AsyncBufReadExt;

    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    loop {
        if tty {
            print!("scg> ");
            // Prompts are not newline-terminated, so without this the prompt appears
            // after the answer to the command it was asking for.
            let _ = std::io::stdout().flush();
        }
        let line = match lines.next_line().await {
            Ok(Some(l)) => l,
            Ok(None) => {
                if tty {
                    println!();
                }
                break;
            }
            Err(e) => {
                // A read error on stdin is not recoverable by trying again — a loop
                // that retried would spin.
                eprintln!("cannot read stdin: {e}");
                break;
            }
        };
        if !tty {
            echo(false, &line);
        }

        match parse(&line) {
            Ok(None) => continue,
            Ok(Some(cmd)) => {
                if !session.run(cmd).await? {
                    break;
                }
            }
            // A bad command is not a reason to end the session.
            Err(e) => println!("{e}"),
        }
    }
    Ok(())
}

/// Echo a command when the output is not attached to a terminal.
///
/// A piped script's transcript is otherwise a wall of answers with nothing saying what
/// was asked.
fn echo(tty: bool, cmd: &str) {
    let cmd = cmd.trim();
    if cmd.is_empty() || cmd.starts_with('#') {
        return;
    }
    if !tty {
        println!("scg> {cmd}");
    } else {
        println!("\n> {cmd}");
    }
}

fn build_scorer(spec: &str, workers: usize) -> anyhow::Result<Arc<dyn Scorer>> {
    match spec.trim() {
        "rules" => Ok(Arc::new(RuleScorer::new())),
        "always-review" => Ok(Arc::new(AlwaysReviewScorer::new(
            "the `always-review` scorer was selected; every decision degrades",
        ))),
        other => scg_inference::scorer_from_spec(other, workers).map_err(|e| {
            anyhow::anyhow!(
                "could not build scorer `{other}`: {e}\n\
                 available: rules, always-review, stub, malformed, ollama[:<model>], \
                 http://<host>:<port>/<base>, llama:<path.gguf>, api:<base-url>"
            )
        }),
    }
}

fn build_config(args: &Args) -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.epistemic.enabled = !args.no_epistemic;
    cfg.epistemic.interval = std::time::Duration::from_secs(args.epistemic_interval_secs.max(1));
    cfg.metabolism.enabled = !args.no_metabolism;
    cfg.metabolism.tick = std::time::Duration::from_secs(args.metabolism_tick_secs.max(1));
    cfg.agents.enabled = !args.no_agents;
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> Args {
        Args::parse_from(["scg"])
    }

    #[test]
    fn the_default_run_needs_nothing_installed() {
        // The whole point of the defaults: a fresh checkout on a machine with no model
        // server, no network, and no C++ toolchain still exercises every path.
        let a = args();
        assert_eq!(a.scorer, "rules");
        assert_eq!(a.reasoner, "extractive");
        assert_eq!(a.embedder, "hash");
        assert!(build_scorer(&a.scorer, a.workers).is_ok());
        assert!(scg_inference::reasoner_from_spec(&a.reasoner, a.workers).is_ok());
        assert!(scg_inference::embedder_from_spec(&a.embedder, a.workers).is_ok());
    }

    #[test]
    fn a_backend_that_does_not_exist_is_an_error_not_a_downgrade() {
        // A run that quietly measured a stub and reported it as a model is the worst
        // outcome available here.
        let err = match build_scorer("wombat", 2) {
            Ok(_) => panic!("expected failure for backend wombat"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("wombat"), "{err}");
        assert!(err.contains("available"), "{err}");
    }

    #[test]
    fn a_bare_invocation_lands_at_a_prompt() {
        let a = args();
        assert!(a.ingest.is_empty() && a.ask.is_empty());
        // `interactive` is false, but the derived condition in `main` is
        // `interactive || !one_shot` — a bare `scg` is a shell.
        assert!(!a.interactive);
    }

    #[test]
    fn sweeps_can_be_turned_off_and_are_never_zero_when_on() {
        // A zero-second interval is a busy loop, not a fast sweep.
        let a = Args::parse_from(["scg", "--epistemic-interval-secs", "0"]);
        let cfg = build_config(&a);
        assert!(cfg.epistemic.enabled);
        assert_eq!(cfg.epistemic.interval, std::time::Duration::from_secs(1));

        let off = Args::parse_from(["scg", "--no-epistemic", "--no-metabolism", "--no-agents"]);
        let cfg = build_config(&off);
        assert!(!cfg.epistemic.enabled);
        assert!(!cfg.metabolism.enabled);
        assert!(!cfg.agents.enabled);
    }

    #[test]
    fn chunking_flags_reach_the_chunker() {
        let a = Args::parse_from(["scg", "--target-chars", "300", "--overlap-chars", "40"]);
        let cfg = ChunkConfig {
            target_chars: a.target_chars,
            overlap_chars: a.overlap_chars,
            ..ChunkConfig::default()
        }
        .normalized();
        assert_eq!(cfg.target_chars, 300);
        assert_eq!(cfg.overlap_chars, 40);
        // And the cap it inherits is still one a node will actually hold.
        assert!(cfg.max_chars <= scg_core::MAX_CHUNK_CHARS);
    }
}
