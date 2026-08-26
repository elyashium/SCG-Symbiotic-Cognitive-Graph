//! Metabolism: the background process that lets the graph forget.
//!
//! This is deliberately simple. An earlier design gave each node an energy
//! budget it spent on reasoning and had to earn back, which sounds appealing and
//! has a failure mode nobody wants to debug at a demo: starvation cascades,
//! where a busy region of the graph runs out of budget and stops detecting
//! precisely when it matters most. Decay-and-prune buys the thing that actually
//! matters — a false positive fades instead of being permanent — for about
//! thirty lines.

use crate::config::EngineConfig;
use crate::event::{Event, Message};
use crate::registry::GraphRegistry;
use std::sync::Arc;
use tokio::task::JoinHandle;

pub fn spawn_metabolism(registry: Arc<GraphRegistry>, cfg: Arc<EngineConfig>) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !cfg.metabolism.enabled {
            return;
        }
        let mut interval = tokio::time::interval(cfg.metabolism.tick);
        // Skip missed ticks rather than firing a burst to catch up: a burst would
        // apply several decays' worth of sweeps back to back, and while the decay
        // maths is time-scaled and would survive that, the in-flight counter
        // would spike and confuse quiescence detection.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The first tick fires immediately; consume it so a fresh graph is not
        // swept before anything has been ingested.
        interval.tick().await;
        loop {
            interval.tick().await;
            let delivered = registry.broadcast_to_all(|| Message::Event(Event::MetabolicTick));
            tracing::trace!(delivered, "metabolic sweep");
        }
    })
}
