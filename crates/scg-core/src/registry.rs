//! The mailbox directory.
//!
//! This is the only shared structure in the engine, and it deliberately holds
//! *no* node state — just an address per node id plus the immutable entity type.
//! That distinction is the whole difference between an actor graph and a graph
//! behind a mutex: a lock over node data serialises every node's updates behind
//! one writer, and invites exactly the bug of mutating a peer through a read
//! guard. There is nothing here to mutate.

use crate::event::{Message, ObservabilityEvent};
use crate::types::{ChunkQuery, EntityType, NodeId, NodeSnapshot, RetrievedChunk};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};

struct MailboxEntry {
    tx: mpsc::UnboundedSender<Message>,
    entity_type: EntityType,
}

pub struct GraphRegistry {
    mailboxes: RwLock<HashMap<NodeId, MailboxEntry>>,
    /// Messages sent but not yet fully handled. Quiescence — "the graph has
    /// finished reacting" — is this reaching zero, which the eval harness needs
    /// in order to know when to snapshot.
    ///
    /// Incremented by the sender before the message enters the channel, and
    /// decremented by the receiving actor only *after* its handler returns. A
    /// handler that sends three new messages therefore increments to 4 before
    /// dropping to 3, so the counter can never bottom out mid-cascade.
    in_flight: AtomicUsize,
    observer: broadcast::Sender<ObservabilityEvent>,
    spawned: AtomicU64,
    pruned: AtomicU64,
    messages_sent: AtomicU64,
    undeliverable: AtomicU64,
    diagnoses: AtomicU64,
    reviews: AtomicU64,
    implicit_edges: AtomicU64,
}

/// Recover the guard from a poisoned lock instead of propagating the panic.
///
/// A poisoned lock here means some other task panicked while holding it. Since
/// the map only ever contains channel senders and a copy of the entity type,
/// there is no invariant a panic could have left half-applied, so continuing is
/// safe and strictly better than taking the whole graph down.
macro_rules! read_guard {
    ($lock:expr) => {
        match $lock.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    };
}

macro_rules! write_guard {
    ($lock:expr) => {
        match $lock.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    };
}

impl GraphRegistry {
    pub fn new(observer: broadcast::Sender<ObservabilityEvent>) -> Self {
        GraphRegistry {
            mailboxes: RwLock::new(HashMap::new()),
            in_flight: AtomicUsize::new(0),
            observer,
            spawned: AtomicU64::new(0),
            pruned: AtomicU64::new(0),
            messages_sent: AtomicU64::new(0),
            undeliverable: AtomicU64::new(0),
            diagnoses: AtomicU64::new(0),
            reviews: AtomicU64::new(0),
            implicit_edges: AtomicU64::new(0),
        }
    }

    pub fn observer(&self) -> broadcast::Sender<ObservabilityEvent> {
        self.observer.clone()
    }

    pub fn emit(&self, ev: ObservabilityEvent) {
        // A send error just means nobody is listening (no websocket client, no
        // eval collector). That is normal, not a failure.
        let _ = self.observer.send(ev);
    }

    pub(crate) fn register(
        &self,
        id: NodeId,
        entity_type: EntityType,
        tx: mpsc::UnboundedSender<Message>,
    ) {
        let mut g = write_guard!(self.mailboxes);
        g.insert(id, MailboxEntry { tx, entity_type });
        self.spawned.fetch_add(1, Ordering::Relaxed);
    }

    /// Give up a node's address. Purely a removal — it does **not** count a prune.
    ///
    /// Three different things deregister: a metabolic prune, a broadcast shutdown,
    /// and a node whose senders have all gone away. Counting all three as prunes
    /// made `stats().pruned` equal to the number of nodes ever torn down, so a
    /// report line reading `pruned 4213` described a graph reset rather than
    /// anything metabolism did. [`note_pruned`](Self::note_pruned) is the prune
    /// counter, and only the prune path calls it.
    pub(crate) fn deregister(&self, id: &str) {
        let mut g = write_guard!(self.mailboxes);
        g.remove(id);
    }

    /// Record that metabolism collected a node. Called only from the prune path.
    pub(crate) fn note_pruned(&self) {
        self.pruned.fetch_add(1, Ordering::Relaxed);
    }

    /// Deliver a message. Returns false if the node does not exist (or has
    /// already exited), which is an ordinary outcome in a graph where
    /// metabolism removes nodes concurrently — not an error.
    ///
    /// Mailboxes are unbounded on purpose. With bounded channels, `send` blocks
    /// when a mailbox is full, and two nodes each blocked sending to the other's
    /// full mailbox deadlock permanently. Unbounded trades memory for a
    /// structural guarantee that no node-to-node send can ever block, which
    /// also keeps this function synchronous — so the lock guard provably never
    /// spans an await.
    pub fn send(&self, to: &str, msg: Message) -> bool {
        let tx = {
            let g = read_guard!(self.mailboxes);
            g.get(to).map(|e| e.tx.clone())
        };
        match tx {
            Some(tx) => {
                self.in_flight.fetch_add(1, Ordering::SeqCst);
                if tx.send(msg).is_err() {
                    // Receiver dropped between the lookup and the send.
                    self.in_flight.fetch_sub(1, Ordering::SeqCst);
                    self.undeliverable.fetch_add(1, Ordering::Relaxed);
                    false
                } else {
                    self.messages_sent.fetch_add(1, Ordering::Relaxed);
                    true
                }
            }
            None => {
                self.undeliverable.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Called by an actor once it has finished handling one message.
    pub(crate) fn message_handled(&self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    pub fn contains(&self, id: &str) -> bool {
        read_guard!(self.mailboxes).contains_key(id)
    }

    pub fn entity_type(&self, id: &str) -> Option<EntityType> {
        read_guard!(self.mailboxes).get(id).map(|e| e.entity_type)
    }

    pub fn len(&self) -> usize {
        read_guard!(self.mailboxes).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn ids(&self) -> Vec<NodeId> {
        read_guard!(self.mailboxes).keys().cloned().collect()
    }

    pub fn ids_of_type(&self, t: EntityType) -> Vec<NodeId> {
        read_guard!(self.mailboxes)
            .iter()
            .filter(|(_, e)| e.entity_type == t)
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Fan a message out to every live node. Used by the metabolic sweep.
    pub fn broadcast_to_all(&self, mut make: impl FnMut() -> Message) -> usize {
        let targets: Vec<mpsc::UnboundedSender<Message>> = {
            let g = read_guard!(self.mailboxes);
            g.values().map(|e| e.tx.clone()).collect()
        };
        let mut delivered = 0;
        for tx in targets {
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            if tx.send(make()).is_err() {
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
            } else {
                delivered += 1;
                self.messages_sent.fetch_add(1, Ordering::Relaxed);
            }
        }
        delivered
    }

    /// Ask a node for its own view of itself.
    ///
    /// Callers outside the graph only. See `Message::Inspect`.
    pub async fn inspect(&self, id: &str, include_audit: bool) -> Option<NodeSnapshot> {
        let (tx, rx) = oneshot::channel();
        if !self.send(
            id,
            Message::Inspect {
                include_audit,
                reply: tx,
            },
        ) {
            return None;
        }
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(snap)) => Some(*snap),
            // Node exited before replying, or took implausibly long. Either way
            // there is no snapshot; the caller decides what that means.
            Ok(Err(_)) | Err(_) => None,
        }
    }

    /// Snapshot every live node.
    ///
    /// All the `Inspect` messages go out first, then the replies are collected.
    /// That makes this concurrent by construction — every node is working on its
    /// own snapshot at the same time — without awaiting one node's reply before
    /// asking the next, which at graph scale would serialise into something
    /// measured in seconds.
    pub async fn inspect_all(&self, include_audit: bool) -> Vec<NodeSnapshot> {
        let ids = self.ids();
        let mut pending = Vec::with_capacity(ids.len());
        // Chunked so a 50k-node graph does not put 50k oneshot channels in
        // flight simultaneously.
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(1024) {
            pending.clear();
            for id in chunk {
                let (tx, rx) = oneshot::channel();
                if self.send(
                    id,
                    Message::Inspect {
                        include_audit,
                        reply: tx,
                    },
                ) {
                    pending.push(rx);
                }
            }
            for rx in pending.drain(..) {
                // A node that exited (pruned mid-sweep) simply drops its sender.
                if let Ok(Ok(snap)) = tokio::time::timeout(Duration::from_secs(10), rx).await {
                    out.push(*snap);
                }
            }
        }
        out
    }

    /// Ask one memory node which of its own chunks match a query.
    ///
    /// Callers outside the graph only, same rule as [`inspect`](Self::inspect). The
    /// node does the comparison and returns text it owns; nothing here holds a copy
    /// of the corpus, which is the point.
    ///
    /// An empty vector means "this node had nothing to offer" and is not
    /// distinguished from "this node is gone" or "this node did not answer in time".
    /// The caller is assembling context out of whatever came back, and all three
    /// cases contribute the same thing to that: nothing.
    pub async fn retrieve(
        &self,
        id: &str,
        query: ChunkQuery,
        timeout: Duration,
    ) -> Vec<RetrievedChunk> {
        let (tx, rx) = oneshot::channel();
        if !self.send(
            id,
            Message::Retrieve {
                query: Box::new(query),
                reply: tx,
            },
        ) {
            return Vec::new();
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(chunks)) => chunks,
            Ok(Err(_)) | Err(_) => Vec::new(),
        }
    }

    /// Query several memory nodes at once.
    ///
    /// Same shape as [`inspect_all`](Self::inspect_all) and for the same reason: all
    /// the queries go out before any reply is awaited, so the nodes score their
    /// chunks concurrently. Awaiting each in turn would multiply one slow node's
    /// `timeout` by the number of nodes consulted, turning a bounded wait into a
    /// bounded-per-node wait — which is how a 500ms budget becomes two seconds.
    ///
    /// Results are flattened and left in per-node reply order; ranking is the
    /// caller's job, because only the caller knows what it is ranking for.
    pub async fn retrieve_many(
        &self,
        ids: &[NodeId],
        query: ChunkQuery,
        timeout: Duration,
    ) -> Vec<RetrievedChunk> {
        let mut pending = Vec::with_capacity(ids.len());
        for id in ids {
            let (tx, rx) = oneshot::channel();
            if self.send(
                id,
                Message::Retrieve {
                    query: Box::new(query.clone()),
                    reply: tx,
                },
            ) {
                pending.push(rx);
            }
        }
        // One deadline for the whole fan-out, not one per node.
        let deadline = tokio::time::Instant::now() + timeout;
        let mut out = Vec::new();
        for rx in pending {
            match tokio::time::timeout_at(deadline, rx).await {
                Ok(Ok(chunks)) => out.extend(chunks),
                Ok(Err(_)) => {}
                // Past the shared deadline. Everything still outstanding is also past
                // it, so stop rather than awaiting each remaining node for zero time.
                Err(_) => break,
            }
        }
        out
    }

    /// Block until the graph stops reacting.
    ///
    /// "Settled" is `in_flight == 0` observed on `stable_polls` consecutive
    /// polls, not just once — a single zero reading can happen in the gap
    /// between a handler decrementing and the next handler's sends landing.
    /// Returns false on timeout, which the harness reports rather than
    /// swallowing, since a graph that never settles invalidates the numbers.
    pub async fn quiesce(
        &self,
        poll: Duration,
        stable_polls: usize,
        timeout: Duration,
    ) -> QuiesceResult {
        let start = std::time::Instant::now();
        let mut stable = 0usize;
        let mut max_seen = 0usize;
        loop {
            let n = self.in_flight();
            max_seen = max_seen.max(n);
            if n == 0 {
                stable += 1;
                if stable >= stable_polls {
                    return QuiesceResult {
                        settled: true,
                        elapsed: start.elapsed(),
                        peak_in_flight: max_seen,
                        residual_in_flight: 0,
                    };
                }
            } else {
                stable = 0;
            }
            if start.elapsed() > timeout {
                return QuiesceResult {
                    settled: false,
                    elapsed: start.elapsed(),
                    peak_in_flight: max_seen,
                    residual_in_flight: n,
                };
            }
            tokio::time::sleep(poll).await;
        }
    }

    pub(crate) fn note_diagnosis(&self) {
        self.diagnoses.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_review(&self) {
        self.reviews.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_implicit_edge(&self) {
        self.implicit_edges.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stats(&self) -> RegistryStats {
        RegistryStats {
            live_nodes: self.len(),
            spawned: self.spawned.load(Ordering::Relaxed),
            pruned: self.pruned.load(Ordering::Relaxed),
            messages_sent: self.messages_sent.load(Ordering::Relaxed),
            undeliverable: self.undeliverable.load(Ordering::Relaxed),
            diagnoses: self.diagnoses.load(Ordering::Relaxed),
            needs_review: self.reviews.load(Ordering::Relaxed),
            implicit_edges: self.implicit_edges.load(Ordering::Relaxed),
            in_flight: self.in_flight(),
        }
    }

    /// Ask every node to exit. Used between eval runs and by `/api/scenario`
    /// reset.
    pub async fn shutdown_all(&self) {
        self.broadcast_to_all(|| Message::Shutdown);
        // Nodes deregister themselves, then drain and account for whatever was
        // queued behind the shutdown (`CognitiveNode::abandon_queued`), so
        // `in_flight` returns to zero rather than keeping a floor.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !self.is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct QuiesceResult {
    pub settled: bool,
    pub elapsed: Duration,
    pub peak_in_flight: usize,
    pub residual_in_flight: usize,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct RegistryStats {
    pub live_nodes: usize,
    pub spawned: u64,
    pub pruned: u64,
    pub messages_sent: u64,
    pub undeliverable: u64,
    pub diagnoses: u64,
    pub needs_review: u64,
    pub implicit_edges: u64,
    pub in_flight: usize,
}
