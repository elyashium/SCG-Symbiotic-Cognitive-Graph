//! The public engine facade.
//!
//! `Engine::start` wires a registry, a scorer, the metabolic sweep, and the
//! epistemic reorganizer into one running system. `Graph` is the ingest surface:
//! spawn a node, connect two nodes, deliver a hard signal. Every one of those
//! operations is a message send — there is no method anywhere in this crate that
//! writes another node's state, and that is checked by the fact that
//! `CognitiveNode` is not publicly constructible.

use crate::config::EngineConfig;
use crate::event::{Event, Message, ObservabilityEvent};
use crate::metabolism::spawn_metabolism;
use crate::epistemic::spawn_reorganizer;
use crate::node::spawn_node;
use crate::registry::GraphRegistry;
use crate::scorer::Scorer;
use crate::types::{EdgeType, EntityType, HardSignalKind, NodeId, PendingEmbedding};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

/// Capacity of the observability broadcast channel.
///
/// A slow consumer (a websocket client on a bad connection) lags and drops
/// messages rather than applying backpressure to the engine. That is the right
/// trade: the dashboard falling behind must never slow down detection. Clients
/// that see `RecvError::Lagged` re-fetch a full snapshot from `/api/graph`.
const OBSERVER_CAPACITY: usize = 16_384;

pub struct Graph {
    pub registry: Arc<GraphRegistry>,
    pub cfg: Arc<EngineConfig>,
    scorer: Arc<dyn Scorer>,
    embeddings: mpsc::UnboundedSender<PendingEmbedding>,
}

impl Graph {
    /// Spawn an actor for this entity if one does not already exist.
    /// Returns true if it was newly created.
    pub fn ensure_node(&self, id: &str, entity_type: EntityType) -> bool {
        spawn_node(
            id.to_string(),
            entity_type,
            self.registry.clone(),
            self.scorer.clone(),
            self.embeddings.clone(),
            self.cfg.clone(),
        )
    }

    /// Connect two entities.
    ///
    /// Both endpoints receive their own `EdgeAdded` event and each maintains its
    /// own copy of the edge. There is no shared edge object to contend over —
    /// which also means the two views can briefly disagree, and that is fine.
    pub fn connect(&self, a: &str, b: &str, kind: EdgeType) -> bool {
        let (Some(a_type), Some(b_type)) = (self.registry.entity_type(a), self.registry.entity_type(b))
        else {
            return false;
        };
        let weight = kind.default_weight();
        let ok_a = self.registry.send(
            a,
            Message::Event(Event::EdgeAdded {
                peer: b.to_string(),
                peer_type: b_type,
                kind,
                weight,
            }),
        );
        let ok_b = self.registry.send(
            b,
            Message::Event(Event::EdgeAdded {
                peer: a.to_string(),
                peer_type: a_type,
                kind,
                weight,
            }),
        );
        if ok_a || ok_b {
            self.registry.emit(ObservabilityEvent::EdgeAdded {
                from: a.to_string(),
                to: b.to_string(),
                kind,
                implicit: false,
                similarity: None,
            });
        }
        ok_a && ok_b
    }

    /// Deliver external evidence. The magnitude comes from config, not the call
    /// site, so a chargeback means the same thing everywhere in the system.
    pub fn hard_signal(&self, id: &str, kind: HardSignalKind) -> bool {
        self.hard_signal_with(id, kind, self.cfg.hard_signal_floor)
    }

    pub fn hard_signal_with(&self, id: &str, kind: HardSignalKind, magnitude: f32) -> bool {
        self.registry.send(
            id,
            Message::Event(Event::HardSignal {
                kind,
                magnitude: crate::types::clamp01(magnitude),
            }),
        )
    }

    /// Convenience for ingest: create both endpoints if needed, then connect.
    pub fn link(
        &self,
        a: &str,
        a_type: EntityType,
        b: &str,
        b_type: EntityType,
        kind: EdgeType,
    ) -> bool {
        self.ensure_node(a, a_type);
        self.ensure_node(b, b_type);
        self.connect(a, b, kind)
    }

    pub fn ids(&self) -> Vec<NodeId> {
        self.registry.ids()
    }
}

pub struct Engine {
    pub graph: Arc<Graph>,
    pub registry: Arc<GraphRegistry>,
    pub cfg: Arc<EngineConfig>,
    observer: broadcast::Sender<ObservabilityEvent>,
    tasks: Vec<JoinHandle<()>>,
}

impl Engine {
    pub fn start(cfg: EngineConfig, scorer: Arc<dyn Scorer>) -> Engine {
        let cfg = Arc::new(cfg);
        let (observer, _) = broadcast::channel(OBSERVER_CAPACITY);
        let registry = Arc::new(GraphRegistry::new(observer.clone()));
        let (embed_tx, embed_rx) = mpsc::unbounded_channel();

        let graph = Arc::new(Graph {
            registry: registry.clone(),
            cfg: cfg.clone(),
            scorer,
            embeddings: embed_tx,
        });

        let tasks = vec![
            spawn_metabolism(registry.clone(), cfg.clone()),
            spawn_reorganizer(registry.clone(), embed_rx, cfg.clone()),
        ];

        Engine {
            graph,
            registry,
            cfg,
            observer,
            tasks,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ObservabilityEvent> {
        self.observer.subscribe()
    }

    pub fn observer(&self) -> broadcast::Sender<ObservabilityEvent> {
        self.observer.clone()
    }

    /// Stop the background sweeps and ask every node to exit, without consuming
    /// the engine.
    ///
    /// Exists for the server's `reset` scenario, where the engine sits behind an
    /// `Arc` shared with in-flight HTTP handlers and therefore cannot be moved out.
    /// `JoinHandle::abort` needs only `&self`, so nothing here requires ownership —
    /// [`Engine::shutdown`] is the owning convenience wrapper, not a different
    /// operation.
    ///
    /// Idempotent: aborting an already-finished task and broadcasting to an empty
    /// registry are both no-ops.
    pub async fn stop(&self) {
        for t in &self.tasks {
            t.abort();
        }
        self.registry.shutdown_all().await;
    }

    /// Stop the background sweeps and ask every node to exit.
    pub async fn shutdown(self) {
        self.stop().await;
    }
}
